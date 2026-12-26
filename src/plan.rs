//! The planner: decides, from what the tests observed at a comparison, which mutations
//! are guaranteed to survive (input gaps) and which ones the tests must be run against.
//!
//! Everything here is pure and works on `D = lhs - rhs`. Integer comparisons are threshold
//! decisions on `D`, and the trace keeps only the observations nearest to zero. The proofs
//! that this summary is enough, and that the survivor range is exact, are in
//! `formal/lean/Planner.lean`.

use serde::Serialize;

/// Outcome of `partial_cmp`, as a bit in [`Obs`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rel {
    Less,
    Equal,
    Greater,
    Unordered,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl CmpOp {
    pub const ALL: [CmpOp; 6] = [
        CmpOp::Lt,
        CmpOp::Le,
        CmpOp::Gt,
        CmpOp::Ge,
        CmpOp::Eq,
        CmpOp::Ne,
    ];

    pub fn code(self) -> u8 {
        match self {
            CmpOp::Lt => 0,
            CmpOp::Le => 1,
            CmpOp::Gt => 2,
            CmpOp::Ge => 3,
            CmpOp::Eq => 4,
            CmpOp::Ne => 5,
        }
    }

    pub fn from_code(code: u8) -> Option<CmpOp> {
        CmpOp::ALL.into_iter().find(|op| op.code() == code)
    }

    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
        }
    }

    pub fn is_ordering(self) -> bool {
        !matches!(self, CmpOp::Eq | CmpOp::Ne)
    }

    /// 4-bit mask of `(lt, eq, gt, un)` relations on which this operator is `true`.
    /// Proven equivalent to [`CmpOp::eval_rel`] in `formal/lean/Planner.lean`.
    #[inline]
    pub fn truth_mask(self) -> u8 {
        match self {
            CmpOp::Lt => 0b0001,
            CmpOp::Le => 0b0011,
            CmpOp::Gt => 0b0100,
            CmpOp::Ge => 0b0110,
            CmpOp::Eq => 0b0010,
            CmpOp::Ne => 0b1101,
        }
    }

    pub fn eval_rel(self, rel: Rel) -> bool {
        let bit = match rel {
            Rel::Less => 1,
            Rel::Equal => 2,
            Rel::Greater => 4,
            Rel::Unordered => 8,
        };
        self.truth_mask() & bit != 0
    }

    /// The operator applied to integer operands whose difference is `d`.
    pub fn eval_d(self, d: i128) -> bool {
        self.eval_rel(match d {
            d if d < 0 => Rel::Less,
            0 => Rel::Equal,
            _ => Rel::Greater,
        })
    }

    /// `<` and `>` as each other and as `==`.
    pub fn mistaken_for(self) -> &'static [CmpOp] {
        match self {
            CmpOp::Lt => &[CmpOp::Eq, CmpOp::Gt],
            CmpOp::Gt => &[CmpOp::Eq, CmpOp::Lt],
            _ => &[],
        }
    }

    pub fn negated(self) -> CmpOp {
        match self {
            CmpOp::Lt => CmpOp::Ge,
            CmpOp::Le => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Le,
            CmpOp::Ge => CmpOp::Lt,
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
        }
    }

    /// `<` <-> `<=`, `>` <-> `>=`: the classic off-by-one.
    pub fn flip_eq(self) -> Option<CmpOp> {
        match self {
            CmpOp::Lt => Some(CmpOp::Le),
            CmpOp::Le => Some(CmpOp::Lt),
            CmpOp::Gt => Some(CmpOp::Ge),
            CmpOp::Ge => Some(CmpOp::Gt),
            CmpOp::Eq | CmpOp::Ne => None,
        }
    }

    /// The shift of the bound that is [`CmpOp::flip_eq`] on integers.
    pub(crate) fn boundary_shift(self) -> Option<i128> {
        match self {
            CmpOp::Lt | CmpOp::Ge => Some(1),
            CmpOp::Le | CmpOp::Gt => Some(-1),
            CmpOp::Eq | CmpOp::Ne => None,
        }
    }

    /// Threshold form over integers: `(up, t0)`. Up family is true iff `D >= t0`,
    /// down family is true iff `D <= t0`.
    fn threshold(self) -> Option<(bool, i128)> {
        match self {
            CmpOp::Ge => Some((true, 0)),
            CmpOp::Gt => Some((true, 1)),
            CmpOp::Le => Some((false, 0)),
            CmpOp::Lt => Some((false, -1)),
            CmpOp::Eq | CmpOp::Ne => None,
        }
    }
}

/// What the tests observed at one comparison, summarised. Merging is commutative,
/// associative and idempotent, so trace lines can be folded in any order.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Obs {
    pub lt: bool,
    pub eq: bool,
    pub gt: bool,
    pub un: bool,
    /// Some observation did not carry integer values, so `max_neg`/`min_pos` are incomplete.
    pub unvalued: bool,
    /// Largest observed `D < 0`.
    pub max_neg: Option<i128>,
    /// Smallest observed `D > 0`.
    pub min_pos: Option<i128>,
    /// Some observation did not carry float values, so the two fields below are incomplete.
    pub unfloat: bool,
    /// Largest observed negative and smallest observed positive float difference.
    pub f_max_neg: Option<f64>,
    pub f_min_pos: Option<f64>,
}

impl Obs {
    /// Observed relations packed as a 4-bit mask (`lt=1, eq=2, gt=4, un=8`).
    #[inline]
    pub fn rels_mask(&self) -> u8 {
        (self.lt as u8) | ((self.eq as u8) << 1) | ((self.gt as u8) << 2) | ((self.un as u8) << 3)
    }

    pub fn reached(&self) -> bool {
        self.rels_mask() != 0
    }

    pub fn valued(&self) -> bool {
        self.reached() && !self.unvalued
    }

    /// Whether every observation was of primitive integers (or `char`), or every one of
    /// floats. The two operands have a type each in the source, so this is what they are:
    /// in a generic function a probe sees no number, whatever the function is called with.
    pub fn primitive(&self) -> bool {
        self.reached() && !(self.unvalued && self.unfloat)
    }

    pub fn merge(&mut self, other: &Obs) {
        self.lt |= other.lt;
        self.eq |= other.eq;
        self.gt |= other.gt;
        self.un |= other.un;
        self.unvalued |= other.unvalued;
        self.max_neg = match (self.max_neg, other.max_neg) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.min_pos = match (self.min_pos, other.min_pos) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.unfloat |= other.unfloat;
        self.f_max_neg = match (self.f_max_neg, other.f_max_neg) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.f_min_pos = match (self.f_min_pos, other.f_min_pos) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    /// Summary of a single observation of integer operands with difference `d`.
    pub fn of_d(d: i128) -> Obs {
        Obs {
            lt: d < 0,
            eq: d == 0,
            gt: d > 0,
            max_neg: (d < 0).then_some(d),
            min_pos: (d > 0).then_some(d),
            unfloat: true,
            ..Obs::default()
        }
    }

    /// Summary of a single observation without integer values.
    pub fn of_rel(rel: Rel) -> Obs {
        Obs {
            lt: rel == Rel::Less,
            eq: rel == Rel::Equal,
            gt: rel == Rel::Greater,
            un: rel == Rel::Unordered,
            unvalued: true,
            unfloat: true,
            ..Obs::default()
        }
    }

    /// Summary of a single observation of float operands with difference `d`.
    pub fn of_f(d: f64) -> Obs {
        Obs {
            lt: d < 0.0,
            eq: d == 0.0,
            gt: d > 0.0,
            unvalued: true,
            f_max_neg: (d < 0.0).then_some(d),
            f_min_pos: (d > 0.0).then_some(d),
            ..Obs::default()
        }
    }

    /// The gap around zero that no float observation fell into, when every observation
    /// was a float and both sides were seen.
    pub fn float_gap(&self) -> Option<(f64, f64)> {
        // Nothing reached leaves both sides of the gap unset.
        if self.unfloat || self.un {
            return None;
        }
        Some((self.f_max_neg?, self.f_min_pos?))
    }

    /// [`Obs::float_gap`] where the tests were on one side only: without an end on the other.
    fn float_gap_on_one_side(&self) -> Option<(f64, f64)> {
        if self.unfloat || self.un || (self.f_max_neg.is_none() && self.f_min_pos.is_none()) {
            return None;
        }
        Some((
            self.f_max_neg.unwrap_or(f64::NEG_INFINITY),
            self.f_min_pos.unwrap_or(f64::INFINITY),
        ))
    }

    /// The differences on the side where `op` has its other outcome, when the tests had one
    /// outcome with equal operands among them: all of that side, since none was there.
    fn float_gap_beside_equal(&self, op: CmpOp) -> Option<(f64, f64)> {
        if self.unfloat || self.un || !self.eq {
            return None;
        }
        Some(match op {
            CmpOp::Lt | CmpOp::Ge => (f64::NEG_INFINITY, 0.0),
            CmpOp::Le | CmpOp::Gt => (0.0, f64::INFINITY),
            CmpOp::Eq | CmpOp::Ne => return None,
        })
    }

    /// Whether `d` itself was observed. Exact only for `d` in `-1..=1` on valued sites.
    fn saw(&self, d: i128) -> bool {
        match d {
            0 => self.eq,
            -1 => self.max_neg == Some(-1),
            1 => self.min_pos == Some(1),
            _ => unreachable!("only the values next to zero can be answered from the summary"),
        }
    }

    /// Largest observation `<= x`, for `x` in `{-1, 0}`.
    fn max_le(&self, x: i128) -> Option<i128> {
        debug_assert!(x == -1 || x == 0);
        if x == 0 && self.eq {
            Some(0)
        } else {
            self.max_neg
        }
    }

    /// Smallest observation `>= x`, for `x` in `{0, 1}`.
    fn min_ge(&self, x: i128) -> Option<i128> {
        debug_assert!(x == 0 || x == 1);
        if x == 0 && self.eq {
            Some(0)
        } else {
            self.min_pos
        }
    }

    /// Whether any observation lies in `lo..=hi`. The interval must touch `-1..=1`
    /// from the inside (no gap between it and zero), which is all the planner needs.
    fn saw_any_in(&self, lo: i128, hi: i128) -> bool {
        if lo > hi {
            return false;
        }
        debug_assert!(
            lo <= 1 && hi >= -1,
            "interval {lo}..={hi} is not anchored at zero"
        );
        let zero = self.eq && lo <= 0 && 0 <= hi;
        let neg = lo <= -1 && self.max_neg.is_some_and(|m| m >= lo);
        let pos = hi >= 1 && self.min_pos.is_some_and(|p| p <= hi);
        zero || neg || pos
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mutation {
    /// Replace the comparison by a constant.
    Const(bool),
    /// Negate the comparison.
    Negate,
    /// Replace the operator.
    Op(CmpOp),
    /// `lhs op rhs + d` (integer operands only).
    Shift(i128),
    /// `lhs op rhs + d` for float operands.
    ShiftF(f64),
    /// Delete a statement.
    Delete,
    /// `&&` <-> `||`.
    LogicSwap,
    /// Ignore the value of the right operand of `&&` / `||` (`a && true`, `a || false`).
    LogicDropRhs,
    /// Ignore the value of the left operand of `&&` / `||`.
    LogicDropLhs,
    /// `+` <-> `-`, `*` <-> `/`, `%` -> `/`, `&` <-> `|`, `^` -> `&`, `<<` <-> `>>`.
    ArithSwap,
    /// The second replacement of an operator: `+` -> `*`, `-` -> `/`, `*` -> `+`,
    /// `/` -> `%`, `%` -> `+`, `&` -> `^`, `|` -> `^`, `^` -> `|`.
    ArithSwap2,
    /// `!x` becomes `x`.
    DropNot,
    /// `a..b` becomes `a..=b` and the other way round.
    RangeEnd,
    /// `a.max(b)` becomes `a.min(b)` and the other way round.
    MinMax,
    /// `v.first()` becomes `v.last()` and the other way round.
    OtherEnd,
    /// `s.starts_with(p)` / `s.ends_with(p)` becomes `s.contains(p)`.
    StrContains,
    /// `s.replace(a, b)` becomes `s.replacen(a, b, 1)` and the other way round.
    StrReplaceMultiplicity,
    /// `x.clamp(lo, hi)` becomes `x.min(hi)` (drop lower bound).
    ClampDropLower,
    /// `x.clamp(lo, hi)` becomes `x.max(lo)` (drop upper bound).
    ClampDropUpper,
    /// First alternative rounding method (`floor`/`ceil`/`round`/`trunc`).
    RoundAlt1,
    /// Second alternative rounding method (`floor`/`ceil`/`round`/`trunc`).
    RoundAlt2,
    /// `iter.all(f)` <-> `iter.any(f)`.
    QuantifierSwap,
    /// `a.saturating_{add,sub,mul}(b)` <-> `a.wrapping_{add,sub,mul}(b)`.
    SaturatingSwap,
    /// First alternative trim method (`trim` -> `trim_start`, `trim_start`/`trim_end` -> `trim`).
    TrimAlt1,
    /// Second alternative trim method (`trim` -> `trim_end`).
    TrimAlt2,
    /// `a.eq_ignore_ascii_case(b)` -> `a == b`.
    StrExactEq,
    /// `x.abs()` -> `x`.
    DropAbs,
    /// `iter.take(n)` -> `iter.take(usize::MAX)` / `iter.skip(n)` -> `iter.skip(0)`.
    IterLimitDrop,
    /// `x.to_be_bytes()` <-> `x.to_le_bytes()`, `x.to_be()` <-> `x.to_le()`.
    EndianSwap,
    /// `x.leading_zeros()` <-> `x.trailing_zeros()`, `leading_ones` <-> `trailing_ones`.
    BitCountSwap,
    /// `break` <-> `continue`.
    LoopCtrlSwap,
    /// `[lit1, lit2, ...].contains(&x)`: drop the literal element at index `0..8`.
    DropLiteralElem(u8),
    /// `iter.position(f)` <-> `iter.rposition(f)`.
    PositionSwap,
}

impl Mutation {
    /// Names the mutant among those of one site that each have an input gap of their own.
    /// `None` for the first of them, and for mutants a site has one input gap for.
    pub(crate) fn further_gap(&self) -> Option<String> {
        match self {
            Mutation::LogicDropLhs
            | Mutation::ArithSwap2
            | Mutation::ClampDropUpper
            | Mutation::RoundAlt2
            | Mutation::TrimAlt2 => Some(self.encode()),
            Mutation::DropLiteralElem(index) if *index > 0 => Some(self.encode()),
            _ => None,
        }
    }

    /// Wire format shared with the injected runtime (`TMT_MUTANT=<site>:<encoded>`).
    pub fn encode(&self) -> String {
        match self {
            Mutation::Const(c) => format!("c{}", *c as u8),
            Mutation::Negate => "neg".to_string(),
            Mutation::Op(op) => format!("op{}", op.code()),
            Mutation::Shift(d) => format!("sh{d}"),
            Mutation::ShiftF(d) => format!("shf{d:?}"),
            Mutation::Delete => "del".to_string(),
            Mutation::LogicSwap => "lsw".to_string(),
            Mutation::LogicDropRhs => "ldr".to_string(),
            Mutation::LogicDropLhs => "ldl".to_string(),
            Mutation::ArithSwap => "asw".to_string(),
            Mutation::ArithSwap2 => "as2".to_string(),
            Mutation::DropNot => "unn".to_string(),
            Mutation::RangeEnd => "rng".to_string(),
            Mutation::MinMax => "mmx".to_string(),
            Mutation::OtherEnd => "end".to_string(),
            Mutation::StrContains => "stc".to_string(),
            Mutation::StrReplaceMultiplicity => "srp".to_string(),
            Mutation::ClampDropLower => "cll".to_string(),
            Mutation::ClampDropUpper => "clu".to_string(),
            Mutation::RoundAlt1 => "rd1".to_string(),
            Mutation::RoundAlt2 => "rd2".to_string(),
            Mutation::QuantifierSwap => "qsw".to_string(),
            Mutation::SaturatingSwap => "sat".to_string(),
            Mutation::TrimAlt1 => "tr1".to_string(),
            Mutation::TrimAlt2 => "tr2".to_string(),
            Mutation::StrExactEq => "seq".to_string(),
            Mutation::DropAbs => "abs".to_string(),
            Mutation::IterLimitDrop => "ilp".to_string(),
            Mutation::EndianSwap => "edn".to_string(),
            Mutation::BitCountSwap => "btc".to_string(),
            Mutation::LoopCtrlSwap => "lpc".to_string(),
            Mutation::DropLiteralElem(idx) => format!("dle{idx}"),
            Mutation::PositionSwap => "psw".to_string(),
        }
    }
}

/// Result of the mutated comparison on integer operands with difference `d`.
pub fn eval_mutated_d(op: CmpOp, m: Mutation, d: i128) -> bool {
    match m {
        Mutation::Const(c) => c,
        Mutation::Negate => !op.eval_d(d),
        Mutation::Op(op2) => op2.eval_d(d),
        Mutation::Shift(s) => op.eval_d(d - s),
        _ => op.eval_d(d),
    }
}

/// Whether some observation in `obs` gets a different result under mutation `m`.
/// A test that is not infected executes the mutant exactly like the original.
pub fn infects(op: CmpOp, m: Mutation, obs: &Obs) -> bool {
    match m {
        Mutation::Const(c) => {
            let mask = if c {
                !op.truth_mask() & 0x0f
            } else {
                op.truth_mask()
            };
            obs.rels_mask() & mask != 0
        }
        Mutation::Op(op2) => obs.rels_mask() & (op.truth_mask() ^ op2.truth_mask()) != 0,
        Mutation::Shift(s) => {
            let Some((lo, hi)) = shift_diff(op, s) else {
                return false;
            };
            if !obs.valued() {
                // Without values we cannot rule the difference out.
                return obs.reached();
            }
            obs.saw_any_in(lo, hi)
        }
        // A float shift is only ever proposed inside the unobserved gap.
        Mutation::ShiftF(s) => match obs.float_gap() {
            Some((lo, hi)) => !(lo < s && s < hi) || obs.eq,
            None => obs.reached(),
        },
        // Negation, and what is not a mutation of a comparison: every execution differs.
        _ => obs.reached(),
    }
}

/// Whether two comparison mutations are universally equivalent on every integer
/// difference `D` in `domain = [lo, hi]` (excluding `D = 0` when `zero_unreachable`).
/// Proven sound in `formal/lean/Planner.lean` (`interval_equiv_from_samples`).
///
/// The planner only coalesces operators when source syntax proves the domain.
pub fn domain_equivalent(
    op: CmpOp,
    m1: Mutation,
    m2: Mutation,
    domain: (i128, i128),
    zero_unreachable: bool,
) -> bool {
    let (lo, hi) = domain;
    let supported = |m: Mutation| match m {
        Mutation::Const(_) | Mutation::Negate | Mutation::Op(_) => true,
        // Runtime `Shift(s)` computes `d - s` in `i128`; exclude domains that can overflow.
        Mutation::Shift(-1) => hi < i128::MAX,
        Mutation::Shift(1) => lo > i128::MIN,
        _ => false,
    };
    if lo > hi || !supported(m1) || !supported(m2) {
        return false;
    }
    let agrees = |d: i128| eval_mutated_d(op, m1, d) == eval_mutated_d(op, m2, d);
    if lo <= -2 && !agrees(-2) {
        return false;
    }
    if 2 <= hi && !agrees(2) {
        return false;
    }
    for d in [-1_i128, 0, 1] {
        if d == 0 && zero_unreachable {
            continue;
        }
        if lo <= d && d <= hi && !agrees(d) {
            return false;
        }
    }
    true
}

// A bare cast target can name a local type, including an identity cast on a
// type with heterogeneous PartialOrd. Require a primitive source as well as
// a matching suffixed literal on the other side. A comparison always yields bool.
fn unsigned_operand(expr: &syn::Expr) -> Option<(&str, bool)> {
    use syn::{Expr, Lit, Type};
    match expr {
        Expr::Paren(p) if p.attrs.is_empty() => unsigned_operand(&p.expr),
        Expr::Lit(lit) if lit.attrs.is_empty() => {
            let Lit::Int(n) = &lit.lit else { return None };
            matches!(n.suffix(), "u8" | "u16" | "u32" | "u64" | "u128" | "usize")
                .then(|| (n.suffix(), n.base10_digits() == "0"))
        }
        Expr::Cast(c) if c.attrs.is_empty() => {
            let Type::Path(t) = &*c.ty else { return None };
            if t.qself.is_some() {
                return None;
            }
            let mut source = &*c.expr;
            while let Expr::Paren(p) = source {
                source = &p.expr;
            }
            let primitive = match source {
                Expr::Lit(l) => matches!(l.lit, Lit::Int(_) | Lit::Bool(_) | Lit::Char(_)),
                Expr::Binary(b) => matches!(
                    b.op,
                    syn::BinOp::Eq(_)
                        | syn::BinOp::Ne(_)
                        | syn::BinOp::Lt(_)
                        | syn::BinOp::Gt(_)
                        | syn::BinOp::Le(_)
                        | syn::BinOp::Ge(_)
                ),
                _ => false,
            };
            let name = ["u8", "u16", "u32", "u64", "u128", "usize"]
                .into_iter()
                .find(|name| t.path.is_ident(name))?;
            primitive.then_some((name, false))
        }
        _ => None,
    }
}

pub(crate) fn coalesce_unsigned(op: CmpOp, lhs: &str, rhs: &str, run: &mut Vec<Mutation>) {
    if run.len() < 2
        || !matches!(op, CmpOp::Gt | CmpOp::Lt)
        || !(lhs.contains('0') || rhs.contains('0'))
    {
        return;
    }
    let (Ok(a), Ok(b)) = (
        syn::parse_str::<syn::Expr>(lhs),
        syn::parse_str::<syn::Expr>(rhs),
    ) else {
        return;
    };
    let (Some((l, left_zero)), Some((r, right_zero))) =
        (unsigned_operand(&a), unsigned_operand(&b))
    else {
        return;
    };
    if l != r || !(left_zero || right_zero) {
        return;
    }
    // Only the sign matters for these operators, even for u128 beyond i128::MAX.
    let domain = if right_zero {
        (0, i128::MAX)
    } else {
        (i128::MIN, 0)
    };
    let eligible = |m| matches!(m, Mutation::Negate | Mutation::Op(_));
    let mut kept = 0;
    for i in 0..run.len() {
        let m = run[i];
        if eligible(m)
            && run[..kept]
                .iter()
                .any(|&prev| eligible(prev) && domain_equivalent(op, prev, m, domain, false))
        {
            continue;
        }
        run[kept] = m;
        kept += 1;
    }
    run.truncate(kept);
}

/// The values of `D` on which `lhs op rhs` and `lhs op rhs + s` disagree.
fn shift_diff(op: CmpOp, s: i128) -> Option<(i128, i128)> {
    let (up, t0) = op.threshold()?;
    let t = t0 + s;
    let (a, b) = (t0.min(t), t0.max(t));
    // Up: true iff D >= threshold, so the two disagree on [a, b - 1].
    // Down: true iff D <= threshold, so they disagree on [a + 1, b].
    Some(if up { (a, b - 1) } else { (a + 1, b) })
}

/// A hole in the test inputs at one comparison: mutations that no test can tell apart
/// from the original, because no test ever feeds the comparison a distinguishing value.
#[derive(Clone, PartialEq, Debug, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum InputGap {
    /// No test executes the comparison.
    Unreached,
    /// The comparison has the same result in every test; `Const(always)` survives.
    OneSided { always: bool },
    /// The same, where the constant is not asked for (see [`uncover`]): `Op(op)` answers
    /// like the original for all that the tests gave it, and not for an input with the
    /// other outcome.
    OneOutcome { always: bool, op: CmpOp },
    /// Every `Shift(d)` with `min_shift <= d <= max_shift`, `d != 0`, survives.
    /// `missing` lists the unobserved values of `D` next to the boundary that would pin it.
    Boundary {
        min_shift: i128,
        max_shift: i128,
        missing: Vec<i128>,
        /// The shifts from the first to the second of these answer like the original
        /// for every value the expression can be (see [`within_reach`]): they are no
        /// mutants. `(0, 0)` when it can be every number.
        #[serde(skip_serializing_if = "no_shift")]
        same: (i128, i128),
    },
    /// The operands were never equal (and carry no integer values); `Op(flipped)` survives.
    /// For floats, `float_gap` is the range of differences no test observed: every
    /// `ShiftF(d)` strictly inside it survives too.
    EqualNeverObserved {
        flipped: CmpOp,
        float_gap: Option<(f64, f64)>,
        /// The operands cannot be equal here (an enclosing `!=` on primitive operands):
        /// `Op(flipped)` answers like the original for every input that can occur, and
        /// equal operands are no input to ask for. Only the float shifts are mutants. Or
        /// the tests had equal operands and nothing on one side (see [`uncover`]): then
        /// `Op(flipped)` is run, and the shifts to that side are what is left here.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        never_equal: bool,
        /// `Op(flipped)` is not asked for (see [`select`]), but the operands can be equal:
        /// that is still an input that tells a float shift apart.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        flip_left_out: bool,
    },
}

fn no_shift(range: &(i128, i128)) -> bool {
    *range == (0, 0)
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct CmpPlan {
    /// The comparison had one outcome in every test and its operand types allow no other
    /// (`x >= 0` for unsigned `x`): whatever encloses it is constant for the same reason.
    pub cannot_differ: bool,
    pub gap: Option<InputGap>,
    /// Mutations that change the outcome of at least one test's observation. Only running
    /// the tests can tell whether an assertion notices.
    pub run: Vec<Mutation>,
}

impl InputGap {
    /// One concrete mutation that the gap lets through, nearest to the original.
    pub fn representative(&self) -> Option<Mutation> {
        match self {
            InputGap::Unreached => None,
            InputGap::OneSided { always } => Some(Mutation::Const(*always)),
            InputGap::OneOutcome { op, .. } => Some(Mutation::Op(*op)),
            InputGap::Boundary {
                min_shift,
                max_shift,
                same,
                ..
            } => {
                // The nearest shift that is a mutant.
                if *max_shift > same.1 {
                    Some(Mutation::Shift(same.1 + 1))
                } else if *min_shift < same.0 {
                    Some(Mutation::Shift(same.0 - 1))
                } else {
                    None
                }
            }
            InputGap::EqualNeverObserved {
                flipped,
                never_equal,
                flip_left_out,
                ..
            } => {
                if *never_equal || *flip_left_out {
                    self.survivors().first().copied()
                } else {
                    Some(Mutation::Op(*flipped))
                }
            }
        }
    }

    /// Up to three concrete mutations the gap lets through, nearest to the original first.
    pub fn survivors(&self) -> Vec<Mutation> {
        match self {
            InputGap::Boundary {
                min_shift,
                max_shift,
                same,
                ..
            } => (1..=3)
                .flat_map(|n| [same.1 + n, same.0 - n])
                .filter(|s| min_shift <= s && s <= max_shift)
                .take(3)
                .map(Mutation::Shift)
                .collect(),
            InputGap::EqualNeverObserved {
                flipped,
                float_gap,
                never_equal,
                flip_left_out,
            } => {
                let mut all = vec![];
                if !never_equal && !flip_left_out {
                    all.push(Mutation::Op(*flipped));
                }
                // Only the shifts that are mutants: half of the smallest differences
                // rounds to zero, which moves nothing.
                if let (Some((lo, hi)), Some(op)) = (float_gap, flipped.flip_eq()) {
                    let half = |end: f64| match end.is_finite() {
                        true => vec![end / 2.0],
                        // No end: a step, and larger ones for literals that a step does
                        // not move.
                        false => FAR_STEPS.map(|step: f64| step.copysign(end)).to_vec(),
                    };
                    all.extend(
                        [half(*hi), half(*lo)]
                            .concat()
                            .into_iter()
                            .filter(|s| {
                                float_shift_witness(op, *s, (*lo, *hi), *never_equal).is_some()
                            })
                            .map(Mutation::ShiftF),
                    );
                }
                all
            }
            other => other.representative().into_iter().collect(),
        }
    }
}

/// Plans one comparison site. `domain` is the range of `D` the operand types allow, when
/// known. It only matters for a condition with a single observed outcome: if the types
/// rule the other outcome out (`x >= 0` for unsigned `x`), there is nothing to report.
pub fn plan_cmp(op: CmpOp, obs: &Obs, domain: Option<(i128, i128)>) -> CmpPlan {
    let mut plan = plan_boundary(op, obs, domain);
    // The other operators a `<` or `>` is commonly mistaken for (the replacements
    // cargo-mutants makes). One that answers like the original for every relation the
    // tests saw runs like the original from the first step to the last and passes them
    // all, which the gap already says. Every other one is run, also where it answers
    // like another mutant for everything that was seen: once a mutant has changed the
    // way the code goes, the comparison meets values the tests never gave it, and there
    // the two may part.
    let rels = obs.rels_mask();
    let op_mask = op.truth_mask();
    for other in op.mistaken_for() {
        if rels & (op_mask ^ other.truth_mask()) != 0 {
            plan.run.push(Mutation::Op(*other));
        }
    }
    // `>` for `<=` and `<` for `>=` are the negation, except for operands that have no
    // order (NaN): there the negation is true and the other operator false. Only
    // integers are known to always have an order. For anything else the two are
    // different mutants and both are run, whether or not the tests gave the comparison
    // such operands: a mutant that changes the way the code goes can be the first to.
    if matches!(op, CmpOp::Le | CmpOp::Ge)
        && !obs.valued()
        && rels & (op_mask ^ op.negated().truth_mask()) != 0
    {
        plan.run.push(Mutation::Op(op.negated()));
    }
    plan
}

/// Plans what a comparison with one outcome hides, where the constant is not asked for.
///
/// "Always true" stands for all that the tests cannot tell at its place: also that none is
/// next to the boundary, and that another operator would give the same. A run for some
/// rules would pass over those in silence. Comes before [`never_equal`] and
/// [`within_reach`], which narrow the result like any other gap; [`select`] comes last.
///
/// One gap is given for a place, as in a whole run: what is behind an operator is seen
/// once that is found out.
pub(crate) fn uncover(
    mut plan: CmpPlan,
    op: CmpOp,
    obs: &Obs,
    domain: Option<(i128, i128)>,
    selects: &dyn Fn(Mutation) -> bool,
) -> CmpPlan {
    let Some(InputGap::OneSided { always }) = plan.gap else {
        return plan;
    };
    if selects(Mutation::Const(always)) {
        return plan;
    }
    plan.gap = None;
    let alike = |other: &CmpOp| obs.rels_mask() & (op.truth_mask() ^ other.truth_mask()) == 0;
    if let Some(other) = (op.mistaken_for().iter().copied())
        .find(|other| alike(other) && selects(Mutation::Op(*other)))
    {
        plan.gap = Some(InputGap::OneOutcome { always, op: other });
        return plan;
    }
    let (Some((up, t0)), Some(flipped)) = (op.threshold(), op.flip_eq()) else {
        return plan;
    };
    if !obs.valued() {
        if obs.eq {
            plan.run.push(Mutation::Op(flipped));
            // Equal operands were seen and are no input to ask for: what is left are the
            // shifts to the side of the other outcome, which no test was on.
            plan.gap = obs
                .float_gap_beside_equal(op)
                .map(|range| InputGap::EqualNeverObserved {
                    flipped,
                    float_gap: Some(range),
                    never_equal: true,
                    flip_left_out: false,
                });
        } else {
            plan.gap = Some(InputGap::EqualNeverObserved {
                flipped,
                float_gap: obs.float_gap_on_one_side(),
                never_equal: false,
                flip_left_out: false,
            });
        }
        return plan;
    }
    // As in `plan_boundary`, with the end of what the operands can be (or a value far
    // out) in place of the side that no test was on.
    let (low, high) = domain.unwrap_or((-FAR_OUT, FAR_OUT));
    let (low, high) = (low.saturating_sub(1), high.saturating_add(1));
    let (w_minus, w_plus) = if up { (t0 - 1, t0) } else { (t0, t0 + 1) };
    let below = obs.max_le(w_minus).unwrap_or(low);
    let above = obs.min_ge(w_plus).unwrap_or(high);
    let (min_shift, max_shift) = if up {
        (below + 1 - t0, above - t0)
    } else {
        (below - t0, above - 1 - t0)
    };
    let mut missing = vec![];
    for (w, shift) in [(w_minus, -1), (w_plus, 1)] {
        if obs.saw(w) {
            plan.run.push(Mutation::Shift(shift));
        } else if below < w && w < above {
            missing.push(w);
        }
    }
    plan.gap = (!missing.is_empty()).then_some(InputGap::Boundary {
        min_shift,
        max_shift,
        missing,
        same: (0, 0),
    });
    plan
}

/// How far a float literal is moved to a side that no test was on, by the first of these
/// that gives another number of its type. The distance between the largest two numbers of
/// a type moves every one of them, and leaves the type from the very largest alone: a
/// larger step does so from others too, and a smaller one is rounded away there.
const FAR_STEPS: [f64; 5] = [
    1.0,
    1e30,
    power_of_two(f32::MAX_EXP - f32::MANTISSA_DIGITS as i32),
    f64::MAX / 4.0,
    power_of_two(f64::MAX_EXP - f64::MANTISSA_DIGITS as i32),
];

/// `2^exponent`, for an exponent of a normal `f64`.
const fn power_of_two(exponent: i32) -> f64 {
    f64::from_bits(((exponent + f64::MAX_EXP - 1) as u64) << (f64::MANTISSA_DIGITS - 1))
}

/// Further than any 64-bit values are apart, and far from the ends of `i128`.
const FAR_OUT: i128 = 1 << 80;

/// Narrows the plan of a comparison to the mutants that `selects` lets through.
pub(crate) fn select(mut plan: CmpPlan, op: CmpOp, selects: &dyn Fn(Mutation) -> bool) -> CmpPlan {
    plan.run.retain(|mutation| selects(*mutation));
    plan.gap = match plan.gap.take() {
        Some(InputGap::Boundary {
            min_shift,
            max_shift,
            missing,
            same,
        }) => {
            let flip = op.boundary_shift().expect("a boundary has a flipped form");
            // The two values of D that straddle the boundary, as in `plan_boundary`; what
            // the operands can be moves them away from it, not across.
            let (minus, plus) = match op.threshold() {
                Some((true, t0)) => (t0 - 1, t0),
                Some((false, t0)) => (t0, t0 + 1),
                None => unreachable!("only orderings have a boundary"),
            };
            let beside_flip = |w: i128| if flip < 0 { w <= minus } else { w >= plus };
            // Every other shift has the names of this one.
            let further = selects(Mutation::Shift(-flip));
            let narrowed = match (selects(Mutation::Shift(flip)), further) {
                (true, true) => InputGap::Boundary {
                    min_shift,
                    max_shift,
                    missing,
                    same,
                },
                (true, false) => InputGap::Boundary {
                    min_shift: min_shift.max(flip.min(0)),
                    max_shift: max_shift.min(flip.max(0)),
                    missing: missing.into_iter().filter(|w| beside_flip(*w)).collect(),
                    same: (same.0.max(flip.min(0)), same.1.min(flip.max(0))),
                },
                (false, true) => {
                    // The flip is left out as if it were no mutant, if it is one here.
                    let same = (
                        same.0.min(flip.min(0).max(min_shift)),
                        same.1.max(flip.max(0).min(max_shift)),
                    );
                    let more = if flip < 0 {
                        min_shift < same.0
                    } else {
                        max_shift > same.1
                    };
                    InputGap::Boundary {
                        min_shift,
                        max_shift,
                        missing: missing
                            .into_iter()
                            .filter(|w| more || !beside_flip(*w))
                            .collect(),
                        same,
                    }
                }
                (false, false) => return CmpPlan { gap: None, ..plan },
            };
            (!narrowed.survivors().is_empty()).then_some(narrowed)
        }
        Some(InputGap::EqualNeverObserved {
            flipped,
            float_gap,
            never_equal,
            flip_left_out,
        }) => {
            let narrowed = InputGap::EqualNeverObserved {
                flipped,
                float_gap: float_gap.filter(|_| selects(Mutation::ShiftF(0.5))),
                never_equal,
                flip_left_out: flip_left_out || !selects(Mutation::Op(flipped)),
            };
            (!narrowed.survivors().is_empty()).then_some(narrowed)
        }
        Some(gap) => {
            let survives = gap.representative().is_none_or(selects);
            survives.then_some(gap)
        }
        None => None,
    };
    plan
}

fn plan_boundary(op: CmpOp, obs: &Obs, domain: Option<(i128, i128)>) -> CmpPlan {
    let rels = obs.rels_mask();
    if rels == 0 {
        return CmpPlan {
            cannot_differ: false,
            gap: Some(InputGap::Unreached),
            run: vec![],
        };
    }
    let op_mask = op.truth_mask();
    let saw_true = rels & op_mask != 0;
    let saw_false = rels & (!op_mask & 0x0f) != 0;
    if !(saw_true && saw_false) {
        let always = saw_true;
        // Can the other outcome happen at all? Only checkable on integers with known types.
        let other_possible = match domain {
            // The domain is an interval that contains the observations, so if the other
            // outcome is possible at all, it is possible next to zero.
            Some((lo, hi)) if obs.valued() => [-1, 0, 1]
                .into_iter()
                .any(|d| lo <= d && d <= hi && op.eval_d(d) != always),
            _ => true,
        };
        return CmpPlan {
            cannot_differ: !other_possible,
            gap: other_possible.then_some(InputGap::OneSided { always }),
            run: vec![Mutation::Negate],
        };
    }

    let Some((up, t0)) = op.threshold() else {
        // `==` / `!=` with both outcomes observed: nothing to shift.
        return CmpPlan {
            cannot_differ: false,
            gap: None,
            run: vec![Mutation::Negate],
        };
    };

    if !obs.valued() {
        let flipped = op
            .flip_eq()
            .expect("ordering operators have a flipped form");
        return if obs.eq {
            CmpPlan {
                cannot_differ: false,
                gap: None,
                run: vec![Mutation::Op(flipped), Mutation::Negate],
            }
        } else {
            CmpPlan {
                cannot_differ: false,
                gap: Some(InputGap::EqualNeverObserved {
                    flipped,
                    float_gap: obs.float_gap(),
                    never_equal: false,
                    flip_left_out: false,
                }),
                run: vec![Mutation::Negate],
            }
        };
    }

    // Nearest observations on each side of the boundary, and the two values of D that
    // straddle it: `w_minus` separates the original from Shift(-1), `w_plus` from Shift(+1).
    let (below, above, w_minus, w_plus) = if up {
        (obs.max_le(t0 - 1), obs.min_ge(t0), t0 - 1, t0)
    } else {
        (obs.max_le(t0), obs.min_ge(t0 + 1), t0, t0 + 1)
    };
    let below = below.expect("both outcomes were observed");
    let above = above.expect("both outcomes were observed");
    let (min_shift, max_shift) = if up {
        (below + 1 - t0, above - t0)
    } else {
        (below - t0, above - 1 - t0)
    };

    // Both outcomes were observed, so both `w_minus` and `w_plus` lie between two observed
    // values: they are inside the operand types' range and the mutants are not equivalent.
    let mut missing = vec![];
    let mut run = vec![];
    for (w, shift) in [(w_minus, -1), (w_plus, 1)] {
        if obs.saw(w) {
            run.push(Mutation::Shift(shift));
        } else {
            missing.push(w);
        }
    }
    run.push(Mutation::Negate);
    let gap = (!missing.is_empty()).then_some(InputGap::Boundary {
        min_shift,
        max_shift,
        missing,
        same: (0, 0),
    });
    CmpPlan {
        cannot_differ: false,
        gap,
        run,
    }
}

/// What an integer expression can be whatever its inputs are, read from how it is
/// written. Each holds also when the arithmetic wraps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reach {
    /// A multiple of this power of two (`x * 8`, `x << 3`).
    Multiples(i128),
    /// Not negative, with no bit outside of this mask (`x & 0xF0`).
    Bits(i128),
    /// Smaller in size than this (`x % 10`).
    Below(i128),
}

impl Reach {
    pub fn holds(self, value: i128) -> bool {
        match self {
            Reach::Multiples(step) => value % step == 0,
            Reach::Bits(mask) => value >= 0 && value & !mask == 0,
            Reach::Below(limit) => -limit < value && value < limit,
        }
    }

    /// What `x << bits` can be for a type whose values go from `low` to `high`. Where
    /// overflow is not checked, a shift by the width of the type or more is a shift by
    /// the remainder: only that many low bits are sure to be zero. `None` when that is
    /// none, or the width cannot be told.
    pub fn of_shift(bits: u32, (low, high): (i128, i128)) -> Option<Reach> {
        let values = high.checked_sub(low)?.checked_add(1)?;
        if values < 2 || values & (values - 1) != 0 {
            return None;
        }
        let effective = bits % values.trailing_zeros();
        (effective > 0).then(|| Reach::Multiples(1 << effective))
    }

    /// The least and the greatest value the expression can be within `low..=high` (the
    /// values of its type); `None` when there is none.
    pub fn within(self, low: i128, high: i128) -> Option<(i128, i128)> {
        let least = if self.holds(low) {
            low
        } else {
            self.next_above(low)?
        };
        let greatest = if self.holds(high) {
            high
        } else {
            self.next_below(high)?
        };
        (least <= greatest).then_some((least, greatest))
    }

    /// The numbers the expression lies between, where it has such bounds.
    pub fn interval(self) -> Option<(i128, i128)> {
        match self {
            Reach::Multiples(_) => None,
            Reach::Bits(mask) => Some((0, mask)),
            Reach::Below(limit) => Some((1 - limit, limit - 1)),
        }
    }

    /// The least value above `value` that the expression can be.
    fn next_above(self, value: i128) -> Option<i128> {
        match self {
            Reach::Multiples(step) => value.div_euclid(step).checked_add(1)?.checked_mul(step),
            Reach::Bits(_) if value < 0 => Some(0),
            Reach::Bits(mask) => {
                let over = value.checked_add(1)?;
                let outside = over & !mask;
                if outside == 0 {
                    return Some(over);
                }
                // The bits from the highest one that is not of the mask down cannot
                // stay: fill them and what else is not of the mask, so that adding one
                // carries into the next bit of the mask above.
                let top = 127 - outside.leading_zeros();
                let low = 1_i128.checked_shl(top + 1)?.checked_sub(1)?;
                let next = (over | !mask | low).wrapping_add(1) & mask;
                (next > value).then_some(next)
            }
            Reach::Below(limit) => {
                let next = value.checked_add(1)?.max(1 - limit);
                (next < limit).then_some(next)
            }
        }
    }

    /// The greatest value below `value` that the expression can be.
    fn next_below(self, value: i128) -> Option<i128> {
        match self {
            Reach::Multiples(step) => value.checked_sub(1)?.div_euclid(step).checked_mul(step),
            Reach::Bits(_) if value <= 0 => None,
            Reach::Bits(mask) => {
                let under = value - 1;
                let outside = under & !mask;
                Some(if outside == 0 {
                    under
                } else {
                    // Below the highest bit that is not of the mask, all of the mask.
                    let top = 127 - outside.leading_zeros();
                    let low = (1_i128 << top) - 1;
                    (under & !low & !(1_i128 << top)) | (mask & low)
                })
            }
            Reach::Below(limit) => {
                let next = value.checked_sub(1)?.min(limit - 1);
                (next > -limit).then_some(next)
            }
        }
    }
}

/// The values a boundary is looked at among: what an expression can be, or every
/// difference but zero.
#[derive(Clone, Copy)]
enum Among {
    Reach(Reach),
    NotZero,
}

impl Among {
    fn holds(self, value: i128) -> bool {
        match self {
            Among::Reach(reach) => reach.holds(value),
            Among::NotZero => value != 0,
        }
    }

    fn next_above(self, value: i128) -> Option<i128> {
        match self {
            Among::Reach(reach) => reach.next_above(value),
            Among::NotZero => value
                .checked_add(1)
                .map(|next| if next == 0 { 1 } else { next }),
        }
    }

    fn next_below(self, value: i128) -> Option<i128> {
        match self {
            Among::Reach(reach) => reach.next_below(value),
            Among::NotZero => value
                .checked_sub(1)
                .map(|next| if next == 0 { -1 } else { next }),
        }
    }
}

/// The boundary gap of `expr op literal` (or `literal op expr`), given what the
/// expression can be at all. `None` when no value it can be lies between the values
/// the tests gave it: every shifted threshold then answers like the original, always.
/// Otherwise the values to add are ones it can be, and a side that has none is left out.
/// It may narrow a gap [`never_equal`] has narrowed already (operands never equal, of
/// which one has a reach): what is left meets both. The other order is not supported.
pub fn within_reach(
    gap: InputGap,
    op: CmpOp,
    obs: &Obs,
    reach: Reach,
    literal: i128,
    literal_is_rhs: bool,
) -> Option<InputGap> {
    boundary_among(gap, op, obs, Among::Reach(reach), literal, literal_is_rhs)
}

/// The gap of a comparison whose operands are never equal where it is made (inside
/// `if a != b { .. }`), for operands whose `==` and whose order say the same: the
/// primitive numbers, `bool` and `char`. For a type that defines them itself the two may
/// disagree, and this must not be asked.
///
/// `a > b` and `a >= b` answer alike then, and so do `a < b` and `a <= b`, for every
/// relation but "equal" (no order included): the operator with the other treatment of
/// "equal" is no mutant, and equal operands are no input to ask for. A threshold moved
/// further is one, where a difference other than zero lies between the differences the
/// tests gave.
///
/// What is dropped: of an integer boundary gap, the shifts that no difference other than
/// zero tells apart (a difference other than zero is at least one); and a gap that names
/// only the operator with the other treatment of "equal". A gap of floats that names a
/// float shift is kept whole: any difference between those the tests gave can be made,
/// and the float shifts there are mutants (the gap then also names that operator, which
/// is no mutant).
pub fn never_equal(gap: InputGap, op: CmpOp, obs: &Obs) -> Option<InputGap> {
    const EQUAL: u8 = 0b0010;
    // The tests saw equal operands: whatever was read from the source does not hold.
    if obs.eq {
        return Some(gap);
    }
    match gap {
        InputGap::EqualNeverObserved {
            flipped, float_gap, ..
        } if op.truth_mask() ^ flipped.truth_mask() == EQUAL => {
            // The flipped operator is no mutant here; the float shifts between the
            // differences the tests gave are, and they alone are named.
            // A gap that has no float shift left that is a mutant hides nothing.
            float_gap
                .map(|range| InputGap::EqualNeverObserved {
                    flipped,
                    float_gap: Some(range),
                    never_equal: true,
                    flip_left_out: false,
                })
                .filter(|gap| !gap.survivors().is_empty())
        }
        gap @ InputGap::Boundary { .. } => boundary_among(gap, op, obs, Among::NotZero, 0, true),
        other => Some(other),
    }
}

/// `op` on a float difference, as the runtime answers it (`rel_of_f` in the runtime).
fn eval_f(op: CmpOp, d: f64) -> bool {
    op.eval_rel(if d < 0.0 {
        Rel::Less
    } else if d == 0.0 {
        Rel::Equal
    } else if d > 0.0 {
        Rel::Greater
    } else {
        Rel::Unordered
    })
}

/// A difference that tells the float shift `s` of `op` apart from the original, when
/// the tests gave the nearest differences `lo` and `hi` on either side of zero: `None`
/// when `s` is no mutant that passes them. The difference lies strictly between the two;
/// where the operands are never equal it is not zero. Half the shift where that is one
/// (halving rounds on the smallest floats, to zero at last), else the shift itself.
pub fn float_shift_witness(
    op: CmpOp,
    s: f64,
    (lo, hi): (f64, f64),
    never_equal: bool,
) -> Option<f64> {
    // A shift the tests find out is no survivor; zero moves nothing.
    let passes = eval_f(op, lo) == eval_f(op, lo - s) && eval_f(op, hi) == eval_f(op, hi - s);
    if !s.is_finite() || s == 0.0 || !passes {
        return None;
    }
    [s / 2.0, s].into_iter().find(|&d| {
        lo < d && d < hi && !(never_equal && d == 0.0) && eval_f(op, d) != eval_f(op, d - s)
    })
}

/// The float literal `literal` moved by the shift `s` the way the mutant is written (up
/// on the right of the comparison, down on the left), in the literal's type (`f32` when
/// `single`): the value the program compares with.
pub fn moved_literal(literal: f64, s: f64, literal_is_rhs: bool, single: bool) -> f64 {
    let round = |v: f64| if single { f64::from(v as f32) } else { v };
    let k = round(literal);
    round(if literal_is_rhs { k + s } else { k - s })
}

/// Where one operand is the float literal `literal` (on the right of the comparison when
/// `literal_is_rhs`), the value of the other operand that tells apart the literal moved by
/// the shift `s` (the mutant as it is written) from the original: `None` when the moved
/// literal is no mutant that passes the tests. The differences the tests gave, `lo` and
/// `hi`, are taken back to operand values; the value returned is one the operand can be,
/// in the literal's type (`f32` when `single`), its difference lies strictly between
/// those two, and it is not the literal where the operands are never equal. Half the
/// shift where that is such a value, else the shift itself (next to a literal, half a
/// step rounds back onto the literal), else the literal itself.
pub fn literal_shift_witness(
    op: CmpOp,
    s: f64,
    (lo, hi): (f64, f64),
    never_equal: bool,
    literal: f64,
    literal_is_rhs: bool,
    single: bool,
) -> Option<f64> {
    let round = |v: f64| if single { f64::from(v as f32) } else { v };
    let k = round(literal);
    let toward = |d: f64| moved_literal(literal, d, literal_is_rhs, single);
    let moved = toward(s);
    if !s.is_finite() || !moved.is_finite() || moved == k {
        return None;
    }
    let difference = |x: f64, at: f64| if literal_is_rhs { x - at } else { at - x };
    let differs = |x: f64| eval_f(op, difference(x, k)) != eval_f(op, difference(x, moved));
    // A moved literal the tests find out is no survivor.
    if differs(toward(lo)) || differs(toward(hi)) {
        return None;
    }
    // The literal itself, last: where the operands can be equal it may be the only one.
    [s / 2.0, s, 0.0].into_iter().map(toward).find(|&x| {
        let d = difference(x, k);
        lo < d && d < hi && !(never_equal && x == k) && differs(x)
    })
}

fn boundary_among(
    gap: InputGap,
    op: CmpOp,
    obs: &Obs,
    reach: Among,
    literal: i128,
    literal_is_rhs: bool,
) -> Option<InputGap> {
    let InputGap::Boundary {
        min_shift,
        max_shift,
        missing,
        same,
    } = gap
    else {
        return Some(gap);
    };
    let Some((up, t0)) = op.threshold() else {
        return Some(InputGap::Boundary {
            min_shift,
            max_shift,
            missing,
            same,
        });
    };
    // As in `plan_boundary`: the nearest differences seen on each side, and the two
    // next to the boundary.
    let (below, above, w_minus, w_plus) = if up {
        (obs.max_le(t0 - 1), obs.min_ge(t0), t0 - 1, t0)
    } else {
        (obs.max_le(t0), obs.min_ge(t0 + 1), t0, t0 + 1)
    };
    // A side that no test was on ends where the gap does (see `uncover`).
    let below = below.unwrap_or(if up {
        min_shift + t0 - 1
    } else {
        min_shift + t0
    });
    let above = above.unwrap_or(if up {
        max_shift + t0
    } else {
        max_shift + 1 + t0
    });
    // The expression's value for a difference, and back.
    let value = |d: i128| {
        if literal_is_rhs {
            literal.checked_add(d)
        } else {
            literal.checked_sub(d)
        }
    };
    let difference = |v: i128| {
        if literal_is_rhs {
            v.checked_sub(literal)
        } else {
            literal.checked_sub(v)
        }
    };
    // The nearest difference the expression can make, from `start` towards `bound`
    // (which it stops short of).
    let nearest = |start: i128, bound: i128| -> Option<i128> {
        if (start < bound) != (start <= bound) || start == bound {
            return None;
        }
        let (from, to) = (value(start)?, value(bound)?);
        let found = if reach.holds(from) {
            from
        } else if to > from {
            reach.next_above(from)?
        } else {
            reach.next_below(from)?
        };
        let inside = if to > from { found < to } else { found > to };
        inside.then(|| difference(found)).flatten()
    };
    // The difference asked for on each side, nearest the boundary: `w_minus` or `w_plus`
    // as `plan_boundary` gives the gap, or, once the gap has been narrowed already (by
    // `never_equal`, before `within_reach`), the difference that left, further out. The
    // search goes on outward from there, so that what is asked for keeps meeting the
    // earlier narrowing too; a side that is gone stays gone. (A side `plan_boundary`
    // asks nothing for is one the tests gave `w` on: `below` or `above` is `w` then.)
    let asked_below = missing
        .iter()
        .copied()
        .filter(|&m| below < m && m <= w_minus)
        .max();
    let asked_above = missing
        .iter()
        .copied()
        .filter(|&m| w_plus <= m && m < above)
        .min();
    let down = asked_below.and_then(|m| nearest(m, below));
    let up_side = asked_above.and_then(|m| nearest(m, above));
    let missing: Vec<i128> = [down, up_side].into_iter().flatten().collect();
    if missing.is_empty() {
        return None;
    }
    // A threshold moved by less than it takes to reach the nearest value the expression
    // can be, on either side, answers like the original for all of them. Where there is
    // no such value short of what the tests gave, that is the whole side.
    let (first_under, first_over) = (down.unwrap_or(below), up_side.unwrap_or(above));
    let same = if up {
        (first_under - t0 + 1, first_over - t0)
    } else {
        (first_under - t0, first_over - t0 - 1)
    };
    Some(InputGap::Boundary {
        min_shift,
        max_shift,
        missing,
        same: (same.0.max(min_shift).min(0), same.1.min(max_shift).max(0)),
    })
}

/// What the tests observed at `a && b` / `a || b`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LogicObs {
    /// The left operand decided alone (false for `&&`, true for `||`).
    pub short: bool,
    pub rhs_true: bool,
    pub rhs_false: bool,
    /// The right operand was started. Where it gave no value (a panic, a `?`, a
    /// `return`) this is all there is to see of the expression having been executed.
    pub rhs_started: bool,
}

impl LogicObs {
    pub fn from_bits(bits: u8) -> LogicObs {
        LogicObs {
            short: bits & 1 != 0,
            rhs_true: bits & 2 != 0,
            rhs_false: bits & 4 != 0,
            rhs_started: bits & 8 != 0,
        }
    }

    pub fn merge(&mut self, other: &LogicObs) {
        self.short |= other.short;
        self.rhs_true |= other.rhs_true;
        self.rhs_false |= other.rhs_false;
        self.rhs_started |= other.rhs_started;
    }

    pub fn reached(&self) -> bool {
        self.short || self.rhs_true || self.rhs_false || self.rhs_started
    }

    /// The value of the whole expression, if it was the same in every observation.
    pub fn constant_value(&self, and: bool) -> Option<bool> {
        // A short circuit yields false for `&&` and true for `||`.
        let saw_true = self.rhs_true || (self.short && !and);
        let saw_false = self.rhs_false || (self.short && and);
        match (saw_true, saw_false) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }

    /// The right operand was evaluated and its value decided the result.
    fn rhs_decided(&self, and: bool) -> bool {
        if and { self.rhs_false } else { self.rhs_true }
    }

    /// Every observed evaluation produced a boolean value where `a && b == a || b`
    /// (all `(false, false)` for `||`, or all `(true, true)` for `&&`).
    ///
    /// When the right operand only started without producing a value (panic / early exit),
    /// swapping the operator skips that evaluation, so this returns `false`.
    pub fn swap_never_changes_value(&self, and: bool) -> bool {
        !self.short && !self.rhs_decided(and) && (self.rhs_true || self.rhs_false)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LogicGap {
    Unreached,
    /// No test has the right operand decide the result: `LogicDropRhs` survives.
    RhsNeverDecides,
    /// No test has the left operand decide the result: `LogicDropLhs` survives.
    LhsNeverDecides,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct LogicPlan {
    pub gaps: Vec<LogicGap>,
    pub run: Vec<Mutation>,
}

/// Whether a test with these observations can execute differently under `m`.
/// Swapping the operator changes when the right operand is evaluated, so it is treated as
/// infecting every test that reaches the expression.
pub fn logic_infects(and: bool, m: Mutation, obs: &LogicObs) -> bool {
    match m {
        Mutation::LogicDropRhs => obs.rhs_decided(and),
        Mutation::LogicDropLhs => obs.short,
        _ => obs.reached(),
    }
}

pub fn plan_logic(and: bool, obs: &LogicObs) -> LogicPlan {
    if !obs.reached() {
        return LogicPlan {
            gaps: vec![LogicGap::Unreached],
            run: vec![],
        };
    }
    let mut plan = LogicPlan::default();
    for (m, gap) in [
        (Mutation::LogicDropRhs, LogicGap::RhsNeverDecides),
        (Mutation::LogicDropLhs, LogicGap::LhsNeverDecides),
    ] {
        if logic_infects(and, m, obs) {
            plan.run.push(m);
        } else {
            plan.gaps.push(gap);
        }
    }
    plan.run.push(Mutation::LogicSwap);
    plan
}

/// What the tests observed at an arithmetic operator on primitive numbers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ArithObs {
    /// The swapped operator gave the same result.
    pub same: bool,
    /// The swapped operator gave a different result.
    pub differs: bool,
    /// The operands were not primitive numbers: nothing can be said.
    pub opaque: bool,
    /// The same for the operator's second replacement, where it has one.
    pub same2: bool,
    pub differs2: bool,
}

impl ArithObs {
    pub fn from_bits(bits: u8) -> ArithObs {
        ArithObs {
            same: bits & 1 != 0,
            differs: bits & 2 != 0,
            opaque: bits & 4 != 0,
            same2: bits & 8 != 0,
            differs2: bits & 16 != 0,
        }
    }

    pub fn merge(&mut self, other: &ArithObs) {
        self.same |= other.same;
        self.differs |= other.differs;
        self.opaque |= other.opaque;
        self.same2 |= other.same2;
        self.differs2 |= other.differs2;
    }

    /// The observations as they are for the second replacement.
    pub fn second(&self) -> ArithObs {
        ArithObs {
            same: self.same2,
            differs: self.differs2,
            opaque: self.opaque,
            same2: false,
            differs2: false,
        }
    }

    /// Whether mutation `m` computes another value in this test.
    pub fn infected_by(&self, m: Mutation) -> bool {
        if matches!(
            m,
            Mutation::ArithSwap2
                | Mutation::ClampDropUpper
                | Mutation::RoundAlt2
                | Mutation::TrimAlt2
        ) {
            self.differs2
        } else {
            self.differs
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArithPlan {
    Unreached,
    /// Not primitive numbers: not mutated.
    Opaque,
    /// The swapped operator agrees on every observed pair of operands: it survives.
    NeverDiffers,
    /// Some test computes a different value: run `ArithSwap` against those tests.
    Run,
}

pub fn plan_arith(obs: &ArithObs) -> ArithPlan {
    if obs.differs {
        ArithPlan::Run
    } else if obs.same {
        ArithPlan::NeverDiffers
    } else if obs.opaque {
        ArithPlan::Opaque
    } else {
        ArithPlan::Unreached
    }
}

/// What a `-> bool` function returned at its normal exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ReturnObs {
    pub saw_true: bool,
    pub saw_false: bool,
}

impl ReturnObs {
    pub fn from_bits(bits: u8) -> ReturnObs {
        ReturnObs {
            saw_true: bits & 1 != 0,
            saw_false: bits & 2 != 0,
        }
    }

    pub fn merge(&mut self, other: &ReturnObs) {
        self.saw_true |= other.saw_true;
        self.saw_false |= other.saw_false;
    }

    pub fn reached(&self) -> bool {
        self.saw_true || self.saw_false
    }

    /// Whether replacing the returned value by `value` changes anything for this test.
    pub fn infected_by_const(&self, value: bool) -> bool {
        if value { self.saw_false } else { self.saw_true }
    }
}

/// Observations at a `[lit1, lit2, ...].contains(&x)` site.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LitSetObs {
    pub reached: bool,
    pub opaque: bool,
    /// Bit `i` (`0..8`) is set when the argument equaled literal element `i`.
    pub matched: u8,
}

impl LitSetObs {
    pub fn from_bits(bits: u16) -> LitSetObs {
        LitSetObs {
            reached: bits & 256 != 0,
            opaque: bits & 512 != 0,
            matched: (bits & 0xFF) as u8,
        }
    }

    pub fn merge(&mut self, other: &LitSetObs) {
        self.reached |= other.reached;
        self.opaque |= other.opaque;
        self.matched |= other.matched;
    }

    pub fn matched_elem(&self, idx: u8) -> bool {
        idx < 8 && (self.matched & (1u8 << idx)) != 0
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct ReturnPlan {
    pub unreached: bool,
    /// The function returned only this value: `Const(value)` survives.
    pub always: Option<bool>,
    pub run: Vec<Mutation>,
}

/// Plans a function returning `Option<T>`, where `saw_true` stands for `Some` and
/// `saw_false` for `None`. The result can be replaced by `None` but not by a `Some`.
pub fn plan_option_return(obs: &ReturnObs) -> ReturnPlan {
    match (obs.saw_true, obs.saw_false) {
        (false, false) => ReturnPlan {
            unreached: true,
            ..ReturnPlan::default()
        },
        // Never `Some`: always returning `None` passes every test.
        (false, true) => ReturnPlan {
            unreached: false,
            always: Some(false),
            run: vec![],
        },
        (true, _) => ReturnPlan {
            unreached: false,
            always: None,
            run: vec![Mutation::Const(false)],
        },
    }
}

pub fn plan_return(obs: &ReturnObs) -> ReturnPlan {
    match (obs.saw_true, obs.saw_false) {
        (false, false) => ReturnPlan {
            unreached: true,
            ..ReturnPlan::default()
        },
        (true, true) => ReturnPlan {
            run: vec![Mutation::Const(true), Mutation::Const(false)],
            ..ReturnPlan::default()
        },
        (always, _) => ReturnPlan {
            unreached: false,
            always: Some(always),
            run: vec![Mutation::Const(!always)],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REACHES: [Reach; 5] = [
        Reach::Multiples(4),
        Reach::Multiples(8),
        Reach::Bits(0b1010),
        Reach::Bits(0b0110),
        Reach::Below(5),
    ];

    #[test]
    fn operands_are_primitive_only_if_every_observation_had_a_value() {
        assert!(!Obs::default().primitive(), "nothing was seen");
        let whole = Obs::of_d(1);
        let float = Obs::of_f(0.5);
        let other = Obs::of_rel(Rel::Less);
        assert!(whole.primitive() && float.primitive() && !other.primitive());
        let mut mixed = whole;
        mixed.merge(&other);
        assert!(!mixed.primitive());
        let mut both = whole;
        both.merge(&Obs::of_d(-3));
        assert!(both.primitive());
    }

    #[test]
    fn the_next_value_an_expression_can_be() {
        for reach in REACHES {
            for value in -40..=40_i128 {
                let above = (value + 1..=80).find(|v| reach.holds(*v));
                let below = (-80..value).rev().find(|v| reach.holds(*v));
                assert_eq!(reach.next_above(value), above, "{reach:?} above {value}");
                assert_eq!(reach.next_below(value), below, "{reach:?} below {value}");
            }
        }
        // At the ends of the numbers there is no next one.
        assert_eq!(Reach::Multiples(8).next_above(i128::MAX), None);
        assert_eq!(Reach::Multiples(8).next_below(i128::MIN), None);
        assert_eq!(Reach::Below(5).next_above(i128::MAX), None);
        assert_eq!(Reach::Below(5).next_below(i128::MIN), None);
        assert_eq!(Reach::Bits(i128::MAX).next_above(i128::MAX), None);
        assert!(Reach::Bits(0xF0).holds(0x30) && !Reach::Bits(0xF0).holds(0x31));
        assert!(!Reach::Bits(0xF0).holds(-16));
    }

    /// Every pair of values the expression can be, one on each side of the boundary,
    /// as what the tests saw: the gap that is left is checked against all the values
    /// the expression can be.
    #[test]
    fn a_gap_is_kept_only_for_values_the_expression_can_be() {
        let mut dropped = 0;
        let mut kept = 0;
        for reach in REACHES {
            let can_be: Vec<i128> = (-24..=24).filter(|v| reach.holds(*v)).collect();
            for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
                for literal in -6..=14_i128 {
                    for literal_is_rhs in [true, false] {
                        let d_of = |v: i128| {
                            if literal_is_rhs {
                                v - literal
                            } else {
                                literal - v
                            }
                        };
                        for &low in &can_be {
                            for &high in can_be.iter().filter(|v| **v > low) {
                                let mut obs = Obs::of_d(d_of(low));
                                obs.merge(&Obs::of_d(d_of(high)));
                                let Some(gap @ InputGap::Boundary { .. }) =
                                    plan_boundary(op, &obs, None).gap
                                else {
                                    continue;
                                };
                                let InputGap::Boundary {
                                    min_shift,
                                    max_shift,
                                    ..
                                } = gap.clone()
                                else {
                                    unreachable!()
                                };
                                // A threshold moved by `shift` answers `op` for the
                                // difference less the shift.
                                let differs = |shift: i128, v: i128| {
                                    op.eval_d(d_of(v)) != op.eval_d(d_of(v) - shift)
                                };
                                let told_apart =
                                    |shift: i128| can_be.iter().any(|v| differs(shift, *v));
                                let case = format!(
                                    "{reach:?} {op:?} literal {literal} rhs {literal_is_rhs}, saw {low} and {high}"
                                );
                                match within_reach(gap, op, &obs, reach, literal, literal_is_rhs) {
                                    None => {
                                        // Nothing it can be tells any of them apart.
                                        for shift in min_shift..=max_shift {
                                            assert!(!told_apart(shift), "{case}: shift {shift}");
                                        }
                                        dropped += 1;
                                    }
                                    Some(InputGap::Boundary {
                                        min_shift: least,
                                        max_shift: most,
                                        missing,
                                        same,
                                    }) => {
                                        assert!(!missing.is_empty(), "{case}");
                                        assert_eq!((least, most), (min_shift, max_shift), "{case}");
                                        for d in &missing {
                                            let v = if literal_is_rhs {
                                                literal + d
                                            } else {
                                                literal - d
                                            };
                                            assert!(reach.holds(v), "{case}: {v}");
                                            assert!(low < v && v < high, "{case}: {v}");
                                        }
                                        // The shifts called the same are exactly those that
                                        // nothing the expression can be tells apart.
                                        assert!(same.0 <= 0 && 0 <= same.1, "{case}: {same:?}");
                                        for shift in least..=most {
                                            assert_eq!(
                                                same.0 <= shift && shift <= same.1,
                                                !told_apart(shift),
                                                "{case}: shift {shift}, same {same:?}"
                                            );
                                        }
                                        // The values to add find out every other one of a
                                        // side that has a value to add.
                                        let gap = InputGap::Boundary {
                                            min_shift: least,
                                            max_shift: most,
                                            missing: missing.clone(),
                                            same,
                                        };
                                        for mutation in gap.survivors() {
                                            let Mutation::Shift(shift) = mutation else {
                                                panic!("{case}: {mutation:?}")
                                            };
                                            assert!(told_apart(shift), "{case}: shift {shift}");
                                        }
                                        assert!(gap.representative().is_some(), "{case}");
                                        kept += 1;
                                    }
                                    Some(other) => panic!("{case}: {other:?}"),
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            dropped > 100 && kept > 1000,
            "{dropped} dropped, {kept} kept"
        );
    }

    #[test]
    fn an_outcome_no_value_gives_is_not_asked_for() {
        // `n % 10 < 10` is true for whatever `n` is, `flags & 0xF0 > 0xF0` never is.
        for (reach, literal, op, differs) in [
            (Reach::Below(10), 10, CmpOp::Lt, false),
            (Reach::Below(10), 9, CmpOp::Lt, true),
            (Reach::Below(10), -10, CmpOp::Gt, false),
            (Reach::Bits(0xF0), 0xF0, CmpOp::Gt, false),
            (Reach::Bits(0xF0), 0xF0, CmpOp::Ge, true),
            (Reach::Bits(0xF0), 0, CmpOp::Lt, false),
        ] {
            let (lo, hi) = reach.interval().unwrap();
            assert!((lo..=hi).all(|v| !reach.holds(v) || (lo <= v && v <= hi)));
            assert!(reach.holds(lo) && reach.holds(hi), "{reach:?}");
            assert!(!reach.holds(lo - 1) && !reach.holds(hi + 1), "{reach:?}");
            let can_differ = (lo..=hi)
                .filter(|v| reach.holds(*v))
                .map(|v| op.eval_d(v - literal))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == 2;
            assert_eq!(can_differ, differs, "{reach:?} {op:?} {literal}");
            // One value seen: the plan asks for the other outcome only if there is one.
            let seen = (lo..=hi).find(|v| reach.holds(*v)).unwrap();
            let plan = plan_cmp(
                op,
                &Obs::of_d(seen - literal),
                Some((lo - literal, hi - literal)),
            );
            assert_eq!(plan.cannot_differ, !differs, "{reach:?} {op:?} {literal}");
            assert_eq!(plan.gap.is_some(), differs, "{reach:?} {op:?} {literal}");
        }
        assert_eq!(Reach::Multiples(8).interval(), None);
    }

    #[test]
    fn a_shift_is_a_multiple_by_the_bits_that_are_shifted_in_fact() {
        let (byte, signed_byte) = ((0, 255), (-128, 127));
        for (bits, range, expected) in [
            (3, byte, Some(Reach::Multiples(8))),
            (7, byte, Some(Reach::Multiples(128))),
            // By the width and more: the remainder is what is shifted.
            (8, byte, None),
            (9, byte, Some(Reach::Multiples(2))),
            (16, byte, None),
            (9, signed_byte, Some(Reach::Multiples(2))),
            (33, (0, u32::MAX as i128), Some(Reach::Multiples(2))),
            (3, (0, u32::MAX as i128), Some(Reach::Multiples(8))),
            // No width to tell: nothing is said.
            (3, (0, 9), None),
            (3, (0, 0), None),
            (3, (5, 4), None),
            (3, (i128::MIN, i128::MAX), None),
        ] {
            assert_eq!(Reach::of_shift(bits, range), expected, "{bits} {range:?}");
        }
        // Against what a byte does when overflow is not checked.
        for bits in 1..=20u32 {
            let reach = Reach::of_shift(bits, byte);
            for n in 0..=255u8 {
                let shifted = i128::from(n.wrapping_shl(bits));
                assert!(
                    reach.is_none_or(|reach| reach.holds(shifted)),
                    "{n} << {bits}"
                );
            }
        }
    }

    #[test]
    fn the_ends_of_what_an_expression_can_be_in_its_type() {
        for reach in REACHES {
            for (low, high) in [(0, 255), (-128, 127), (0, 0), (3, 3), (5, 9)] {
                let all: Vec<i128> = (low..=high).filter(|v| reach.holds(*v)).collect();
                assert_eq!(
                    reach.within(low, high),
                    all.first().copied().zip(all.last().copied()),
                    "{reach:?} in {low}..={high}"
                );
            }
        }
        // `x << 1` of a byte is 254 at most: `< 255` has no other outcome.
        assert_eq!(Reach::Multiples(2).within(0, 255), Some((0, 254)));
    }

    #[test]
    fn gaps_of_another_kind_are_not_touched() {
        let obs = Obs::of_d(3);
        for gap in [
            InputGap::Unreached,
            InputGap::OneSided { always: true },
            InputGap::EqualNeverObserved {
                flipped: CmpOp::Le,
                float_gap: None,
                never_equal: false,
                flip_left_out: false,
            },
        ] {
            assert_eq!(
                within_reach(gap.clone(), CmpOp::Lt, &obs, Reach::Multiples(8), 20, true),
                Some(gap)
            );
        }
        // `blocks * 8 > 20` seen at 16 and 24: nothing between them is a multiple of 8.
        let mut obs = Obs::of_d(16 - 20);
        obs.merge(&Obs::of_d(24 - 20));
        let gap = plan_boundary(CmpOp::Gt, &obs, None).gap.unwrap();
        assert_eq!(
            within_reach(gap, CmpOp::Gt, &obs, Reach::Multiples(8), 20, true),
            None
        );
        // Seen at 8 and 40: 16 and 24 are the values next to the boundary.
        let mut obs = Obs::of_d(8 - 20);
        obs.merge(&Obs::of_d(40 - 20));
        let gap = plan_boundary(CmpOp::Gt, &obs, None).gap.unwrap();
        assert_eq!(
            within_reach(gap, CmpOp::Gt, &obs, Reach::Multiples(8), 20, true),
            Some(InputGap::Boundary {
                min_shift: -12,
                max_shift: 19,
                missing: vec![-4, 4],
                // `> 16` to `> 23` answer like `> 20` for 16 and 24, and all between.
                same: (-4, 3),
            })
        );
    }

    fn obs_of(ds: &[i128]) -> Obs {
        let mut obs = Obs::default();
        for d in ds {
            obs.merge(&Obs::of_d(*d));
        }
        obs
    }

    fn rel_of(d: i128) -> Rel {
        match d {
            d if d < 0 => Rel::Less,
            0 => Rel::Equal,
            _ => Rel::Greater,
        }
    }

    /// Ground truth: does any concrete observation change under the mutation?
    fn brute_infects(op: CmpOp, m: Mutation, ds: &[i128]) -> bool {
        ds.iter()
            .any(|d| op.eval_d(*d) != eval_mutated_d(op, m, *d))
    }

    #[test]
    fn is_eligible_example_from_the_readme() {
        // `age >= 18`, tests pass 17 and 20: D = -1 and 2.
        let plan = plan_cmp(CmpOp::Ge, &obs_of(&[-1, 2]), None);
        assert_eq!(
            plan.gap,
            Some(InputGap::Boundary {
                min_shift: 0,
                max_shift: 2,
                missing: vec![0],
                same: (0, 0),
            })
        );
        // 17 is observed, so `age >= 17` flips a test outcome and has to be run.
        assert_eq!(plan.run, vec![Mutation::Shift(-1), Mutation::Negate]);
        assert_eq!(plan.gap.unwrap().representative(), Some(Mutation::Shift(1)));
    }

    /// Every operator `<` and `>` are mistaken for is accounted for, whatever the tests
    /// saw: it answers like the original for all of it and passes (a gap says so), or
    /// it is run. It is never left to another mutant that answers alike: two mutants
    /// that both change the way the code goes meet different values afterwards.
    #[test]
    fn the_operators_a_comparison_is_mistaken_for() {
        let rels = [Rel::Less, Rel::Equal, Rel::Greater, Rel::Unordered];
        for op in [CmpOp::Lt, CmpOp::Gt] {
            for seen in 1u8..16 {
                let mut obs = Obs::default();
                let seen: Vec<Rel> = (0..4)
                    .filter(|i| seen & (1 << i) != 0)
                    .map(|i| rels[i])
                    .collect();
                for rel in &seen {
                    obs.merge(&Obs::of_rel(*rel));
                }
                let plan = plan_cmp(op, &obs, None);
                for other in op.mistaken_for() {
                    let like_the_original = seen
                        .iter()
                        .all(|rel| other.eval_rel(*rel) == op.eval_rel(*rel));
                    let what = format!("{op:?} as {other:?} with {seen:?}: {plan:?}");
                    let run = plan
                        .run
                        .iter()
                        .filter(|m| **m == Mutation::Op(*other))
                        .count();
                    if like_the_original {
                        assert!(plan.gap.is_some(), "{what}");
                        assert_eq!(run, 0, "{what}");
                    } else {
                        assert_eq!(run, 1, "{what}");
                    }
                }
            }
        }
        // The other operators get nothing added.
        for op in [CmpOp::Le, CmpOp::Ge, CmpOp::Eq, CmpOp::Ne] {
            assert!(op.mistaken_for().is_empty());
        }
        // `>` for `<=` and `<` for `>=` are the negation unless the operands have no
        // order, and only integers are known to always have one. For anything else the
        // operator is run beside the negation wherever it answers otherwise than the
        // original, whether or not the tests gave operands without an order.
        let seen = |rels: &[Rel]| {
            let mut obs = Obs::default();
            for rel in rels {
                obs.merge(&Obs::of_rel(*rel));
            }
            obs
        };
        for (op, reverse) in [(CmpOp::Ge, CmpOp::Lt), (CmpOp::Le, CmpOp::Gt)] {
            let run = |rels: &[Rel]| plan_cmp(op, &seen(rels), None).run;
            let reversed = |rels: &[Rel]| run(rels).contains(&Mutation::Op(reverse));
            assert!(reversed(&[Rel::Unordered, Rel::Less]), "{op:?}");
            assert!(reversed(&[Rel::Less, Rel::Greater]), "{op:?}");
            assert!(reversed(&[Rel::Less, Rel::Equal, Rel::Greater]), "{op:?}");
            // Where the operator answers like the original for all that was seen, it
            // passes and is not run: only operands without an order, or only the side
            // on which both are false.
            assert_eq!(run(&[Rel::Unordered]), vec![Mutation::Negate], "{op:?}");
            // Integers: the negation is the operator, at every distance.
            for ds in [&[-1i128, 1][..], &[-2, 0, 3], &[0, 1]] {
                let plan = plan_cmp(op, &obs_of(ds), None);
                assert!(!plan.run.contains(&Mutation::Op(reverse)), "{op:?} {ds:?}");
            }
            for d in -3..=3 {
                assert_eq!(eval_mutated_d(op, Mutation::Negate, d), reverse.eval_d(d));
            }
        }
        // `!=` for `==` is the negation with and without an order.
        let run = plan_cmp(CmpOp::Eq, &seen(&[Rel::Unordered, Rel::Equal]), None).run;
        assert_eq!(run, vec![Mutation::Negate]);
        // Seen above the bound only, `>=` and `>` in place of `<` answer alike, and
        // both are run: the first step they change, they go different ways.
        let plan = plan_cmp(CmpOp::Lt, &Obs::of_rel(Rel::Greater), None);
        assert_eq!(plan.run, vec![Mutation::Negate, Mutation::Op(CmpOp::Gt)]);
    }

    #[test]
    fn pinned_boundary_has_no_input_gap() {
        for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
            let plan = plan_cmp(op, &obs_of(&[-1, 0, 1]), None);
            assert_eq!(plan.gap, None, "{op:?}");
            // With all three relations seen, no two operators answer alike.
            let mut run = vec![Mutation::Shift(-1), Mutation::Shift(1), Mutation::Negate];
            run.extend(op.mistaken_for().iter().map(|other| Mutation::Op(*other)));
            assert_eq!(plan.run, run, "{op:?}");
        }
    }

    #[test]
    fn unreached_site() {
        let plan = plan_cmp(CmpOp::Lt, &Obs::default(), None);
        assert_eq!(
            plan,
            CmpPlan {
                cannot_differ: false,
                gap: Some(InputGap::Unreached),
                run: vec![]
            }
        );
    }

    #[test]
    fn one_sided_condition() {
        let plan = plan_cmp(CmpOp::Gt, &obs_of(&[3, 5]), None);
        assert_eq!(plan.gap, Some(InputGap::OneSided { always: true }));
        // Always true: the negation, `==` and `<` are all false here, and each is run.
        assert_eq!(
            plan.run,
            vec![
                Mutation::Negate,
                Mutation::Op(CmpOp::Eq),
                Mutation::Op(CmpOp::Lt)
            ]
        );
    }

    #[test]
    fn unsigned_compared_with_zero_is_not_reported() {
        // `x >= 0` for unsigned x: D ranges over 0..=MAX, the condition cannot be false.
        let plan = plan_cmp(CmpOp::Ge, &obs_of(&[0, 4]), Some((0, 255)));
        assert_eq!(plan.gap, None);
        assert!(plan.cannot_differ);
        assert!(!plan_cmp(CmpOp::Ge, &obs_of(&[0, 4]), Some((-1, 255))).cannot_differ);
        assert!(!plan_cmp(CmpOp::Ge, &obs_of(&[-1, 4]), Some((-1, 255))).cannot_differ);
        // `x < 0` for unsigned x can never be true either.
        let plan = plan_cmp(CmpOp::Lt, &obs_of(&[0, 4]), Some((0, 255)));
        assert_eq!(plan.gap, None);
        // `x >= 1` for unsigned x written as `x > 0`, observed at 0 and 1: both neighbours
        // are real mutants (`x > -1` is `x >= 0`, which differs at 0).
        let plan = plan_cmp(CmpOp::Gt, &obs_of(&[0, 1]), Some((0, 255)));
        assert_eq!(plan.gap, None);
        // `x == 0` answers like the negation at 0 and 1, and is run all the same.
        assert_eq!(
            plan.run,
            vec![
                Mutation::Shift(-1),
                Mutation::Shift(1),
                Mutation::Negate,
                Mutation::Op(CmpOp::Eq),
                Mutation::Op(CmpOp::Lt)
            ]
        );
        // `x <= 0` for unsigned x, observed at 0 and 1: `x <= -1` is a real mutant too,
        // but `x < 0`-style thresholds below the domain are not counted twice.
        let plan = plan_cmp(CmpOp::Le, &obs_of(&[0, 1]), Some((0, 255)));
        assert_eq!(plan.gap, None);
    }

    #[test]
    fn one_sided_condition_at_the_edge_of_the_type() {
        // Always true, and the only value that makes it false is the type's minimum.
        let plan = plan_cmp(CmpOp::Ge, &obs_of(&[0, 4]), Some((-1, 10)));
        assert_eq!(plan.gap, Some(InputGap::OneSided { always: true }));
        // ... or its maximum.
        let plan = plan_cmp(CmpOp::Le, &obs_of(&[-4, 0]), Some((-10, 1)));
        assert_eq!(plan.gap, Some(InputGap::OneSided { always: true }));
        let plan = plan_cmp(CmpOp::Le, &obs_of(&[-4, 0]), Some((-10, 0)));
        assert_eq!(plan.gap, None);
        // Without values the types are unknown: report.
        let plan = plan_cmp(CmpOp::Ge, &Obs::of_rel(Rel::Greater), Some((0, 10)));
        assert_eq!(plan.gap, Some(InputGap::OneSided { always: true }));
    }

    #[test]
    fn representative_is_the_nearest_survivor() {
        let boundary = |min_shift, max_shift| InputGap::Boundary {
            min_shift,
            max_shift,
            missing: vec![0],
            same: (0, 0),
        };
        assert_eq!(boundary(-3, 1).representative(), Some(Mutation::Shift(1)));
        assert_eq!(boundary(-1, 0).representative(), Some(Mutation::Shift(-1)));
        assert_eq!(boundary(0, 0).representative(), None);
        assert_eq!(InputGap::Unreached.representative(), None);
        assert_eq!(
            InputGap::OneSided { always: false }.representative(),
            Some(Mutation::Const(false))
        );
        assert_eq!(
            InputGap::EqualNeverObserved {
                flipped: CmpOp::Ge,
                float_gap: None,
                never_equal: false,
                flip_left_out: false
            }
            .representative(),
            Some(Mutation::Op(CmpOp::Ge))
        );
    }

    /// Where the operands cannot be equal, the operator with the other treatment of
    /// "equal" answers like the original: it is neither named nor run, and the float
    /// shifts are what the gap lets through.
    #[test]
    fn a_gap_of_operands_that_are_never_equal_names_only_its_float_shifts() {
        let gap = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: Some((-2.0, 2.0)),
            never_equal: true,
            flip_left_out: false,
        };
        assert_eq!(
            gap.survivors(),
            vec![Mutation::ShiftF(1.0), Mutation::ShiftF(-1.0)]
        );
        assert_eq!(gap.representative(), Some(Mutation::ShiftF(1.0)));
        let without_floats = InputGap::EqualNeverObserved {
            flipped: CmpOp::Ge,
            float_gap: None,
            never_equal: true,
            flip_left_out: false,
        };
        assert_eq!(without_floats.survivors(), vec![]);
        assert_eq!(without_floats.representative(), None);
    }

    /// `a && b` / `a || b` with the tool's mutants, as a reference evaluator. Returns the
    /// result and whether the right operand was evaluated.
    fn eval_logic(and: bool, m: Option<Mutation>, a: bool, b: bool) -> (bool, bool) {
        let decided = |and: bool| if and { !a } else { a };
        match m {
            None => {
                if decided(and) {
                    (a, false)
                } else {
                    (b, true)
                }
            }
            Some(Mutation::LogicSwap) => {
                if decided(!and) {
                    (a, false)
                } else {
                    (b, true)
                }
            }
            // The right operand is evaluated as in the original, but its value is ignored.
            Some(Mutation::LogicDropRhs) => (a, !decided(and)),
            Some(Mutation::LogicDropLhs) => (b, true),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn logic_plans_match_a_reference_evaluator() {
        let cases = [(false, false), (false, true), (true, false), (true, true)];
        for and in [true, false] {
            for mask in 0u32..16 {
                let seen: Vec<(bool, bool)> = cases
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| (mask & (1 << i) != 0).then_some(*c))
                    .collect();
                let mut obs = LogicObs::default();
                for (a, b) in &seen {
                    let (_, evaluated) = eval_logic(and, None, *a, *b);
                    obs.short |= !evaluated;
                    obs.rhs_true |= evaluated && *b;
                    obs.rhs_false |= evaluated && !*b;
                }
                let ctx = format!("and={and} seen={seen:?}");
                let differs = |m: Mutation| {
                    seen.iter().any(|(a, b)| {
                        eval_logic(and, None, *a, *b) != eval_logic(and, Some(m), *a, *b)
                    })
                };
                let plan = plan_logic(and, &obs);
                if seen.is_empty() {
                    assert_eq!(
                        plan,
                        LogicPlan {
                            gaps: vec![LogicGap::Unreached],
                            run: vec![]
                        }
                    );
                    continue;
                }
                for (m, gap) in [
                    (Mutation::LogicDropRhs, LogicGap::RhsNeverDecides),
                    (Mutation::LogicDropLhs, LogicGap::LhsNeverDecides),
                ] {
                    // Exact: a gap iff no observed case evaluates differently.
                    assert_eq!(plan.gaps.contains(&gap), !differs(m), "{gap:?} {ctx}");
                    assert_eq!(plan.run.contains(&m), differs(m), "{m:?} {ctx}");
                    assert_eq!(logic_infects(and, m, &obs), differs(m), "{m:?} {ctx}");
                }
                // The swap is always run: never claimed safe.
                assert!(plan.run.contains(&Mutation::LogicSwap), "{ctx}");
                assert!(logic_infects(and, Mutation::LogicSwap, &obs), "{ctx}");
            }
        }
        // A right operand that was started and gave no value (it panicked, or left the
        // function): the expression was executed, the operator swapped is run against
        // this test, and the other two change nothing in it.
        let started = LogicObs::from_bits(8);
        assert!(started.rhs_started && started.reached());
        for and in [true, false] {
            let plan = plan_logic(and, &started);
            assert_eq!(plan.run, vec![Mutation::LogicSwap]);
            assert_eq!(
                plan.gaps,
                vec![LogicGap::RhsNeverDecides, LogicGap::LhsNeverDecides]
            );
            assert!(logic_infects(and, Mutation::LogicSwap, &started));
            assert!(!logic_infects(and, Mutation::LogicDropRhs, &started));
            assert!(!logic_infects(and, Mutation::LogicDropLhs, &started));
        }
        let mut merged = LogicObs::from_bits(2);
        merged.merge(&started);
        assert_eq!(merged, LogicObs::from_bits(10));
        assert_eq!(
            LogicObs::from_bits(5),
            LogicObs {
                short: true,
                rhs_true: false,
                rhs_false: true,
                rhs_started: false,
            }
        );
        assert_eq!(
            LogicObs::from_bits(2),
            LogicObs {
                short: false,
                rhs_true: true,
                rhs_false: false,
                rhs_started: false,
            }
        );
    }

    #[test]
    fn return_plans() {
        assert_eq!(
            plan_return(&ReturnObs::from_bits(0)),
            ReturnPlan {
                unreached: true,
                always: None,
                run: vec![]
            }
        );
        assert_eq!(
            plan_return(&ReturnObs::from_bits(1)),
            ReturnPlan {
                unreached: false,
                always: Some(true),
                run: vec![Mutation::Const(false)]
            }
        );
        assert_eq!(
            plan_return(&ReturnObs::from_bits(2)),
            ReturnPlan {
                unreached: false,
                always: Some(false),
                run: vec![Mutation::Const(true)]
            }
        );
        assert_eq!(
            plan_return(&ReturnObs::from_bits(3)),
            ReturnPlan {
                unreached: false,
                always: None,
                run: vec![Mutation::Const(true), Mutation::Const(false)]
            }
        );
        // Forcing the value a test already sees changes nothing for that test.
        for bits in 0u8..4 {
            let obs = ReturnObs::from_bits(bits);
            assert_eq!(obs.infected_by_const(true), obs.saw_false);
            assert_eq!(obs.infected_by_const(false), obs.saw_true);
            assert_eq!(obs.reached(), bits != 0);
            let plan = plan_return(&obs);
            for m in &plan.run {
                let Mutation::Const(value) = m else { panic!() };
                assert!(
                    obs.infected_by_const(*value),
                    "a run mutant must change some test"
                );
            }
            if let Some(always) = plan.always {
                assert!(
                    !obs.infected_by_const(always),
                    "the survivor changes no test"
                );
            }
        }
        let mut merged = ReturnObs::from_bits(1);
        merged.merge(&ReturnObs::from_bits(2));
        assert_eq!(
            merged,
            ReturnObs {
                saw_true: true,
                saw_false: true
            }
        );
    }

    #[test]
    fn logic_constant_value() {
        let cases = [(false, false), (false, true), (true, false), (true, true)];
        for and in [true, false] {
            for mask in 0u32..16 {
                let seen: Vec<(bool, bool)> = cases
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| (mask & (1 << i) != 0).then_some(*c))
                    .collect();
                let mut obs = LogicObs::default();
                let mut values = std::collections::BTreeSet::new();
                for (a, b) in &seen {
                    let (value, evaluated) = eval_logic(and, None, *a, *b);
                    values.insert(value);
                    obs.short |= !evaluated;
                    obs.rhs_true |= evaluated && *b;
                    obs.rhs_false |= evaluated && !*b;
                }
                let expected = if values.len() == 1 {
                    values.first().copied()
                } else {
                    None
                };
                assert_eq!(obs.constant_value(and), expected, "and={and} seen={seen:?}");
            }
        }
    }

    #[test]
    fn option_return_plans() {
        let plan = |bits| plan_option_return(&ReturnObs::from_bits(bits));
        assert_eq!(
            plan(0),
            ReturnPlan {
                unreached: true,
                always: None,
                run: vec![]
            }
        );
        // Only `None` was ever returned: "always None" changes nothing.
        assert_eq!(
            plan(2),
            ReturnPlan {
                unreached: false,
                always: Some(false),
                run: vec![]
            }
        );
        // `Some` was returned: replacing it by `None` has to be run, against those tests.
        for bits in [1, 3] {
            assert_eq!(
                plan(bits),
                ReturnPlan {
                    unreached: false,
                    always: None,
                    run: vec![Mutation::Const(false)]
                }
            );
            assert!(ReturnObs::from_bits(bits).infected_by_const(false));
        }
        assert!(!ReturnObs::from_bits(2).infected_by_const(false));
    }

    #[test]
    fn arithmetic_plans() {
        for bits in 0u8..8 {
            let obs = ArithObs::from_bits(bits);
            let expected = if bits & 2 != 0 {
                ArithPlan::Run
            } else if bits & 1 != 0 {
                ArithPlan::NeverDiffers
            } else if bits & 4 != 0 {
                ArithPlan::Opaque
            } else {
                ArithPlan::Unreached
            };
            assert_eq!(plan_arith(&obs), expected, "bits={bits}");
        }
        let mut merged = ArithObs::from_bits(1);
        merged.merge(&ArithObs::from_bits(4));
        assert_eq!(
            merged,
            ArithObs {
                same: true,
                differs: false,
                opaque: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn float_comparison_without_equal_operands() {
        // `celsius > 30.5` with 10.0 and 40.0: differences -20.5 and 9.5.
        let mut obs = Obs::of_f(-20.5);
        obs.merge(&Obs::of_f(9.5));
        let plan = plan_cmp(CmpOp::Gt, &obs, None);
        let gap = plan.gap.expect("a gap");
        assert_eq!(
            gap,
            InputGap::EqualNeverObserved {
                flipped: CmpOp::Ge,
                float_gap: Some((-20.5, 9.5)),
                never_equal: false,
                flip_left_out: false
            }
        );
        assert_eq!(
            gap.survivors(),
            vec![
                Mutation::Op(CmpOp::Ge),
                Mutation::ShiftF(4.75),
                Mutation::ShiftF(-10.25)
            ]
        );
        // Shifts inside the unobserved gap infect nothing; outside it, or once equality
        // has been observed, they do.
        for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
            assert!(!infects(op, Mutation::ShiftF(4.75), &obs));
            assert!(!infects(op, Mutation::ShiftF(-10.25), &obs));
            assert!(infects(op, Mutation::ShiftF(9.5), &obs));
            assert!(infects(op, Mutation::ShiftF(-20.5), &obs));
        }
        let mut with_eq = obs;
        with_eq.merge(&Obs::of_f(0.0));
        assert!(infects(CmpOp::Gt, Mutation::ShiftF(4.75), &with_eq));
        assert_eq!(plan_cmp(CmpOp::Gt, &with_eq, None).gap, None);
        // Mixed with a non-float observation there is no float gap to speak of.
        let mut mixed = obs;
        mixed.merge(&Obs::of_rel(Rel::Less));
        assert_eq!(mixed.float_gap(), None);
        assert!(infects(CmpOp::Gt, Mutation::ShiftF(4.75), &mixed));
        assert_eq!(Obs::of_d(3).float_gap(), None);
    }

    #[test]
    fn survivors_are_listed_nearest_first() {
        let boundary = |min_shift, max_shift| InputGap::Boundary {
            min_shift,
            max_shift,
            missing: vec![0],
            same: (0, 0),
        };
        assert_eq!(
            boundary(-9, 9).survivors(),
            vec![Mutation::Shift(1), Mutation::Shift(-1), Mutation::Shift(2)]
        );
        assert_eq!(boundary(-1, 0).survivors(), vec![Mutation::Shift(-1)]);
        assert_eq!(
            boundary(0, 2).survivors(),
            vec![Mutation::Shift(1), Mutation::Shift(2)]
        );
        assert_eq!(
            InputGap::OneSided { always: true }.survivors(),
            vec![Mutation::Const(true)]
        );
        assert_eq!(InputGap::Unreached.survivors(), vec![]);
    }

    #[test]
    fn single_observation_summaries() {
        let bits = |o: Obs| (o.lt, o.eq, o.gt, o.un);
        assert_eq!(bits(Obs::of_f(-0.5)), (true, false, false, false));
        assert_eq!(bits(Obs::of_f(0.0)), (false, true, false, false));
        assert_eq!(bits(Obs::of_f(0.5)), (false, false, true, false));
        assert_eq!(
            (Obs::of_f(-0.5).f_max_neg, Obs::of_f(-0.5).f_min_pos),
            (Some(-0.5), None)
        );
        assert_eq!(
            (Obs::of_f(0.5).f_max_neg, Obs::of_f(0.5).f_min_pos),
            (None, Some(0.5))
        );
        assert_eq!(
            (Obs::of_f(0.0).f_max_neg, Obs::of_f(0.0).f_min_pos),
            (None, None)
        );
        assert!(Obs::of_f(1.0).unvalued && !Obs::of_f(1.0).unfloat);
        assert!(Obs::of_d(1).unfloat && !Obs::of_d(1).unvalued);

        // Reached through any one relation, including "unordered" alone.
        assert!(Obs::of_rel(Rel::Unordered).reached());
        assert!(!Obs::default().reached());
        // An unreached site has no values, even though nothing contradicts having them.
        assert!(!Obs::default().valued());
        assert!(Obs::of_d(0).valued());
        assert!(!Obs::of_rel(Rel::Equal).valued());

        // A NaN comparison among floats spoils the float gap.
        let mut nan = Obs::of_f(-1.0);
        nan.merge(&Obs::of_f(1.0));
        assert_eq!(nan.float_gap(), Some((-1.0, 1.0)));
        nan.un = true;
        assert_eq!(nan.float_gap(), None);
        assert_eq!(Obs::default().float_gap(), None);
        assert_eq!(Obs::of_f(-1.0).float_gap(), None, "one side only");
    }

    #[test]
    fn interval_queries_look_at_the_right_side_of_zero() {
        // Only positives were observed: an interval of negatives is empty, and vice versa.
        assert!(!obs_of(&[2]).saw_any_in(-3, -1));
        assert!(!obs_of(&[-2]).saw_any_in(1, 3));
        assert!(obs_of(&[-2]).saw_any_in(-3, -1));
        assert!(obs_of(&[2]).saw_any_in(1, 3));
        assert!(!obs_of(&[-4]).saw_any_in(-3, 0));
        assert!(!obs_of(&[4]).saw_any_in(0, 3));
        // A stray value on the far side must not leak into the answer.
        let mut odd = obs_of(&[3]);
        odd.max_neg = Some(5);
        assert!(!odd.saw_any_in(0, 2));
        let mut odd = obs_of(&[-3]);
        odd.min_pos = Some(-5);
        assert!(!odd.saw_any_in(-2, 0));
    }

    #[test]
    fn empty_interval_has_no_observations() {
        assert!(!obs_of(&[-1, 0, 1]).saw_any_in(1, 0));
        assert!(obs_of(&[0]).saw_any_in(0, 0));
    }

    #[test]
    fn unvalued_ordering_without_equal_operands() {
        let mut obs = Obs::of_rel(Rel::Less);
        obs.merge(&Obs::of_rel(Rel::Greater));
        let plan = plan_cmp(CmpOp::Lt, &obs, None);
        assert_eq!(
            plan.gap,
            Some(InputGap::EqualNeverObserved {
                flipped: CmpOp::Le,
                float_gap: None,
                never_equal: false,
                flip_left_out: false
            })
        );
        // Without equal operands `>` answers like the negation; it is run as well.
        assert_eq!(
            plan.run,
            vec![
                Mutation::Negate,
                Mutation::Op(CmpOp::Eq),
                Mutation::Op(CmpOp::Gt)
            ]
        );

        obs.merge(&Obs::of_rel(Rel::Equal));
        let plan = plan_cmp(CmpOp::Lt, &obs, None);
        assert_eq!(plan.gap, None);
        assert_eq!(
            plan.run,
            vec![
                Mutation::Op(CmpOp::Le),
                Mutation::Negate,
                Mutation::Op(CmpOp::Eq),
                Mutation::Op(CmpOp::Gt)
            ]
        );
    }

    #[test]
    fn equality_with_both_outcomes() {
        let plan = plan_cmp(CmpOp::Eq, &obs_of(&[0, 7]), None);
        assert_eq!(
            plan,
            CmpPlan {
                cannot_differ: false,
                gap: None,
                run: vec![Mutation::Negate]
            }
        );
    }

    #[test]
    fn unordered_counts_as_not_equal() {
        let obs = Obs::of_rel(Rel::Unordered);
        assert!(infects(CmpOp::Ne, Mutation::Const(false), &obs));
        assert!(!infects(CmpOp::Lt, Mutation::Op(CmpOp::Ge), &obs));
        assert!(infects(CmpOp::Lt, Mutation::Op(CmpOp::Ne), &obs));
    }

    #[test]
    fn merge_is_a_semilattice() {
        let samples: Vec<Obs> = [-3, -1, 0, 1, 4]
            .into_iter()
            .map(Obs::of_d)
            .chain([
                Obs::of_rel(Rel::Unordered),
                Obs::of_rel(Rel::Less),
                Obs::default(),
            ])
            .collect();
        for a in &samples {
            let mut aa = *a;
            aa.merge(a);
            assert_eq!(aa, *a, "idempotent");
            for b in &samples {
                let (mut ab, mut ba) = (*a, *b);
                ab.merge(b);
                ba.merge(a);
                assert_eq!(ab, ba, "commutative");
                for c in &samples {
                    let mut ab_c = ab;
                    ab_c.merge(c);
                    let mut bc = *b;
                    bc.merge(c);
                    let mut a_bc = *a;
                    a_bc.merge(&bc);
                    assert_eq!(ab_c, a_bc, "associative");
                }
            }
        }
    }

    #[test]
    fn mutation_wire_format() {
        assert_eq!(Mutation::Const(true).encode(), "c1");
        assert_eq!(Mutation::Const(false).encode(), "c0");
        assert_eq!(Mutation::Negate.encode(), "neg");
        assert_eq!(Mutation::Op(CmpOp::Ge).encode(), "op3");
        assert_eq!(Mutation::Shift(-2).encode(), "sh-2");
        assert_eq!(Mutation::Delete.encode(), "del");
        assert_eq!(Mutation::ShiftF(4.75).encode(), "shf4.75");
        assert_eq!(Mutation::ShiftF(-10.0).encode(), "shf-10.0");
        assert_eq!(Mutation::LogicSwap.encode(), "lsw");
        assert_eq!(Mutation::LogicDropRhs.encode(), "ldr");
        assert_eq!(Mutation::LogicDropLhs.encode(), "ldl");
        assert_eq!(Mutation::ArithSwap.encode(), "asw");
        assert_eq!(Mutation::DropNot.encode(), "unn");
        assert_eq!(Mutation::RangeEnd.encode(), "rng");
        assert_eq!(Mutation::MinMax.encode(), "mmx");
        assert_eq!(Mutation::OtherEnd.encode(), "end");
    }

    fn candidate_mutations(op: CmpOp) -> Vec<Mutation> {
        let mut ms = vec![
            Mutation::Const(true),
            Mutation::Const(false),
            Mutation::Negate,
        ];
        ms.extend(CmpOp::ALL.into_iter().map(Mutation::Op));
        if op.is_ordering() {
            ms.extend((-5..=5).filter(|s| *s != 0).map(Mutation::Shift));
        }
        ms
    }

    /// Checks a plan against concrete observations by brute force.
    fn check_plan(op: CmpOp, ds: &[i128], domain: Option<(i128, i128)>) {
        let obs = obs_of(ds);
        let ctx = format!("{op:?} ds={ds:?} domain={domain:?}");
        let (dom_lo, dom_hi) = domain.unwrap_or((-50, 50));
        let differs_somewhere =
            |m: Mutation| (dom_lo..=dom_hi).any(|d| op.eval_d(d) != eval_mutated_d(op, m, d));

        for m in candidate_mutations(op) {
            assert_eq!(
                infects(op, m, &obs),
                brute_infects(op, m, ds),
                "infects {m:?} {ctx}"
            );
        }

        let plan = plan_cmp(op, &obs, domain);
        for m in &plan.run {
            assert!(
                brute_infects(op, *m, ds),
                "run {m:?} must be infected: {ctx}"
            );
            assert!(differs_somewhere(*m), "run {m:?} is equivalent: {ctx}");
        }
        match &plan.gap {
            None => {}
            Some(InputGap::Unreached) => assert!(ds.is_empty(), "{ctx}"),
            Some(InputGap::OneSided { always }) => {
                assert!(ds.iter().all(|d| op.eval_d(*d) == *always), "{ctx}");
                assert!(differs_somewhere(Mutation::Const(*always)), "{ctx}");
            }
            Some(InputGap::Boundary {
                min_shift,
                max_shift,
                missing,
                same: _,
            }) => {
                assert!(*min_shift <= 0 && 0 <= *max_shift, "{ctx}");
                for s in (*min_shift..=*max_shift).filter(|s| *s != 0) {
                    let m = Mutation::Shift(s);
                    assert!(
                        !brute_infects(op, m, ds),
                        "survivor {m:?} is infected: {ctx}"
                    );
                    assert!(differs_somewhere(m), "survivor {m:?} is equivalent: {ctx}");
                }
                if domain.is_none() {
                    // Exactness: one step outside the range is caught by some observation.
                    for s in [min_shift - 1, max_shift + 1] {
                        assert!(
                            brute_infects(op, Mutation::Shift(s), ds),
                            "range not maximal: {ctx}"
                        );
                    }
                }
                assert!(!missing.is_empty(), "{ctx}");
                for w in missing {
                    assert!(!ds.contains(w), "missing value {w} was observed: {ctx}");
                    assert!(
                        dom_lo <= *w && *w <= dom_hi,
                        "missing value {w} out of domain: {ctx}"
                    );
                    let s = if op.eval_d(*w) != eval_mutated_d(op, Mutation::Shift(1), *w) {
                        1
                    } else {
                        -1
                    };
                    assert!(
                        op.eval_d(*w) != eval_mutated_d(op, Mutation::Shift(s), *w),
                        "missing value {w} separates nothing: {ctx}"
                    );
                    assert!(*min_shift <= s && s <= *max_shift, "{ctx}");
                }
            }
            Some(InputGap::OneOutcome { .. }) => panic!("only for a selection: {ctx}"),
            Some(InputGap::EqualNeverObserved { .. }) => panic!("valued site: {ctx}"),
        }
        if let Some(m) = plan.gap.as_ref().and_then(InputGap::representative) {
            assert!(
                !brute_infects(op, m, ds),
                "representative {m:?} is infected: {ctx}"
            );
        }

        // Completeness for the off-by-one mutants: each is a survivor, is run, or is equivalent.
        if op.is_ordering() && ds.iter().any(|d| op.eval_d(*d)) && ds.iter().any(|d| !op.eval_d(*d))
        {
            for s in [-1, 1] {
                let m = Mutation::Shift(s);
                let survivor = matches!(&plan.gap, Some(InputGap::Boundary { min_shift, max_shift, .. })
                    if *min_shift <= s && s <= *max_shift);
                let ran = plan.run.contains(&m);
                assert!(
                    survivor ^ ran || !differs_somewhere(m),
                    "Shift({s}) unaccounted for: survivor={survivor} ran={ran} {ctx}"
                );
            }
        }
    }

    #[test]
    fn exhaustive_small_observation_sets() {
        let universe: Vec<i128> = (-3..=3).collect();
        for op in CmpOp::ALL {
            for mask in 0u32..(1 << universe.len()) {
                let ds: Vec<i128> = universe
                    .iter()
                    .enumerate()
                    .filter_map(|(i, d)| (mask & (1 << i) != 0).then_some(*d))
                    .collect();
                check_plan(op, &ds, None);
                // Domains that contain every observation.
                for (lo, hi) in [(0, 10), (-10, 0), (-2, 2), (1, 9), (-9, -1)] {
                    if ds.iter().all(|d| lo <= *d && *d <= hi) {
                        check_plan(op, &ds, Some((lo, hi)));
                    }
                }
            }
        }
    }

    /// The classes of mutants that a rule filter can tell apart at a comparison.
    fn class_of(op: CmpOp, m: Mutation) -> u32 {
        match m {
            Mutation::Const(_) => 0,
            Mutation::Shift(s) if Some(s) == op.boundary_shift() => 1,
            Mutation::Op(other) if Some(other) == op.flip_eq() => 1,
            Mutation::Shift(_) => 2,
            Mutation::Negate => 3,
            _ => 4,
        }
    }

    /// [`CmpOp::flip_eq`] and [`CmpOp::boundary_shift`] are one program on integers.
    #[test]
    fn the_flip_is_the_bound_moved_by_one() {
        for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
            let shift = Mutation::Shift(op.boundary_shift().unwrap());
            let flip = Mutation::Op(op.flip_eq().unwrap());
            for d in -3..=3 {
                assert_eq!(
                    eval_mutated_d(op, shift, d),
                    eval_mutated_d(op, flip, d),
                    "{op:?} {d}"
                );
            }
        }
    }

    /// Checks a plan narrowed to some classes against the whole one and by brute force.
    /// `reach` is what the operand beside a literal can be.
    fn check_selected(
        op: CmpOp,
        ds: &[i128],
        domain: (i128, i128),
        reach: Option<(Reach, i128)>,
        chosen: u32,
    ) {
        let (lo, hi) = domain;
        let obs = obs_of(ds);
        let selects = |m: Mutation| chosen & (1 << class_of(op, m)) != 0;
        let possible =
            |d: i128| lo <= d && d <= hi && reach.is_none_or(|(reach, k)| reach.holds(k + d));
        // As the driver does it.
        let narrowed = |uncovered: bool| {
            let mut plan = plan_cmp(op, &obs, Some(domain));
            if uncovered {
                plan = uncover(plan, op, &obs, Some(domain), &selects);
            }
            if let Some((reach, k)) = reach {
                plan.gap = (plan.gap).and_then(|gap| within_reach(gap, op, &obs, reach, k, true));
            }
            plan
        };
        let whole = narrowed(false);
        let plan = select(narrowed(true), op, &selects);
        let ctx = || format!("{op:?} ds={ds:?} {domain:?} {reach:?} chosen={chosen:05b}: {plan:?}");
        if chosen == 0b11111 {
            assert_eq!(plan, whole, "{}", ctx());
        }
        for m in &whole.run {
            assert_eq!(plan.run.contains(m), selects(*m), "{m:?} {}", ctx());
        }
        for m in &plan.run {
            assert!(selects(*m) && brute_infects(op, *m, ds), "{m:?} {}", ctx());
        }
        if ds.is_empty() {
            assert_eq!(plan.gap, Some(InputGap::Unreached), "{}", ctx());
            return;
        }
        let differs = |m: Mutation| {
            (lo..=hi).any(|d| possible(d) && op.eval_d(d) != eval_mutated_d(op, m, d))
        };
        let survives = |m: Mutation| selects(m) && differs(m) && !brute_infects(op, m, ds);
        // A bound moved past all that the operands can be is the flip again.
        let is_the_flip_left_out = |m: Mutation| {
            op.boundary_shift()
                .map(Mutation::Shift)
                .is_some_and(|flip| {
                    !selects(flip)
                        && (lo..=hi)
                            .filter(|d| possible(*d))
                            .all(|d| eval_mutated_d(op, flip, d) == eval_mutated_d(op, m, d))
                })
        };
        let survivors = plan.gap.as_ref().map_or(vec![], InputGap::survivors);
        assert_eq!(plan.gap.is_some(), !survivors.is_empty(), "{}", ctx());
        for m in &survivors {
            assert!(survives(*m), "{m:?} {}", ctx());
        }
        if let Some(InputGap::Boundary {
            min_shift,
            max_shift,
            missing,
            same,
        }) = &plan.gap
        {
            assert!(!missing.is_empty(), "{}", ctx());
            assert!(
                *min_shift <= same.0 && same.0 <= 0 && 0 <= same.1 && same.1 <= *max_shift,
                "{}",
                ctx()
            );
            // The number that is reported is that of the shifts that pass.
            let between = (*min_shift..=*max_shift).filter(|s| *s < same.0 || *s > same.1);
            for m in between.clone().map(Mutation::Shift) {
                assert!(survives(m), "{m:?} {}", ctx());
            }
            for w in missing {
                assert!(possible(*w) && !ds.contains(w), "{w} {}", ctx());
                let mut tells = between.clone().map(Mutation::Shift);
                assert!(
                    tells.any(|m| op.eval_d(*w) != eval_mutated_d(op, m, *w)),
                    "{w} finds no survivor: {}",
                    ctx()
                );
            }
        }
        // Nothing that was asked for is passed over in silence. (A condition whose types
        // allow one outcome is no gap in a whole run either.)
        if plan.gap.is_none() && !plan.cannot_differ {
            let operators = op.mistaken_for().iter().copied().map(Mutation::Op);
            let shifts = (-12..=12).filter(|s| *s != 0 && op.is_ordering());
            for m in operators
                .chain(shifts.map(Mutation::Shift))
                .chain([Mutation::Const(true), Mutation::Const(false)])
            {
                assert!(
                    !survives(m) || is_the_flip_left_out(m),
                    "{m:?} is passed over: {}",
                    ctx()
                );
            }
        }
        // The nearest bounds are run where the tests may tell, once no constant stands for
        // them.
        let constant = selects(Mutation::Const(true));
        let nearest = [-1, 1]
            .map(Mutation::Shift)
            .into_iter()
            .filter(|_| op.is_ordering() && !constant && !plan.cannot_differ);
        for m in (op.mistaken_for().iter().copied().map(Mutation::Op)).chain(nearest) {
            // A gap that names an operator comes first: what is behind it waits.
            if matches!(m, Mutation::Shift(_))
                && matches!(plan.gap, Some(InputGap::OneOutcome { .. }))
            {
                continue;
            }
            assert!(
                !selects(m) || !brute_infects(op, m, ds) || plan.run.contains(&m),
                "{m:?} is not run: {}",
                ctx()
            );
        }
    }

    #[test]
    fn a_selected_plan_has_what_was_asked_for_and_nothing_else() {
        let universe: Vec<i128> = (-2..=2).collect();
        for op in CmpOp::ALL {
            for mask in 0u32..(1 << universe.len()) {
                let ds: Vec<i128> = universe
                    .iter()
                    .enumerate()
                    .filter_map(|(i, d)| (mask & (1 << i) != 0).then_some(*d))
                    .collect();
                for (lo, hi) in [(-20, 20), (0, 10), (-10, 0), (1, 9), (-9, -1)] {
                    if ds.iter().all(|d| lo <= *d && *d <= hi) {
                        for chosen in 0..32 {
                            check_selected(op, &ds, (lo, hi), None, chosen);
                        }
                    }
                }
            }
        }
    }

    /// Without types, values far from what was seen are possible on the other side.
    #[test]
    fn a_selected_gap_without_known_types_is_open_on_the_other_side() {
        let shifts = |m: Mutation| matches!(m, Mutation::Shift(_));
        for (op, seen, up) in [
            (CmpOp::Lt, -3, true),
            (CmpOp::Lt, 3, false),
            (CmpOp::Ge, -3, true),
            (CmpOp::Le, 3, false),
        ] {
            let obs = obs_of(&[seen]);
            let plan = uncover(plan_cmp(op, &obs, None), op, &obs, None, &shifts);
            let Some(InputGap::Boundary {
                min_shift,
                max_shift,
                ..
            }) = plan.gap
            else {
                panic!("{op:?} {seen}: {plan:?}")
            };
            let (open, closed) = if up {
                (max_shift, min_shift)
            } else {
                (min_shift, max_shift)
            };
            assert!(open.abs() > 1 << 64, "{op:?} {seen}: {open}");
            assert!(closed.abs() <= 3, "{op:?} {seen}: {closed}");
            assert_eq!(open > 0, up, "{op:?} {seen}");
        }
    }

    #[test]
    fn a_selected_gap_keeps_to_the_values_an_expression_can_be() {
        let values: Vec<i128> = (0..=5).map(|n| n * 4).collect();
        for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
            for literal in 4..=8 {
                for mask in 1u32..(1 << values.len()) {
                    let ds: Vec<i128> = (values.iter().enumerate())
                        .filter_map(|(i, v)| (mask & (1 << i) != 0).then_some(*v - literal))
                        .collect();
                    for chosen in 0..32 {
                        check_selected(
                            op,
                            &ds,
                            (-literal, 20 - literal),
                            Some((Reach::Multiples(4), literal)),
                            chosen,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_selected_plan_without_values_says_what_the_constant_hid() {
        let flip = Mutation::Op(CmpOp::Le);
        let only = |wanted: Mutation| move |m: Mutation| m == wanted;
        let narrowed = |obs: &Obs, never: bool, selects: &dyn Fn(Mutation) -> bool| {
            let mut plan = plan_cmp(CmpOp::Lt, obs, None);
            plan = uncover(plan, CmpOp::Lt, obs, None, selects);
            if never {
                plan.gap = plan.gap.and_then(|gap| never_equal(gap, CmpOp::Lt, obs));
            }
            let plan = select(plan, CmpOp::Lt, selects);
            (plan.gap.map(|gap| gap.survivors()), plan.run)
        };
        let of = |rels: &[Rel]| {
            let mut obs = Obs::default();
            for rel in rels {
                obs.merge(&Obs::of_rel(*rel));
            }
            obs
        };
        // Always true, never equal: the constant is not asked for, the flip is.
        let less = of(&[Rel::Less]);
        assert_eq!(
            narrowed(&less, false, &only(flip)),
            (Some(vec![flip]), vec![])
        );
        // Operands that can never be equal leave nothing.
        assert_eq!(narrowed(&less, true, &only(flip)), (None, vec![]));
        // Always false, and equal once: the flip has another outcome there.
        let equal = of(&[Rel::Equal]);
        assert_eq!(narrowed(&equal, false, &only(flip)), (None, vec![flip]));
        // Always false: `==` and `>` where they were false as well.
        let (is, greater) = (Mutation::Op(CmpOp::Eq), Mutation::Op(CmpOp::Gt));
        let more = of(&[Rel::Greater]);
        assert_eq!(narrowed(&more, false, &only(is)), (Some(vec![is]), vec![]));
        assert_eq!(
            narrowed(&more, false, &only(greater)),
            (None, vec![greater])
        );
        assert_eq!(
            narrowed(&equal, false, &only(greater)),
            (Some(vec![greater]), vec![])
        );
        // Both outcomes, never equal: without the flip there is no gap.
        let both = of(&[Rel::Less, Rel::Greater]);
        assert_eq!(
            narrowed(&both, false, &only(Mutation::Negate)),
            (None, vec![Mutation::Negate])
        );
    }

    #[test]
    fn float_shifts_are_asked_for_without_the_flip() {
        let floats = |m: Mutation| matches!(m, Mutation::ShiftF(_));
        let narrowed = |ds: &[f64]| {
            let mut obs = Obs::default();
            for d in ds {
                obs.merge(&Obs::of_f(*d));
            }
            let plan = plan_cmp(CmpOp::Lt, &obs, None);
            let plan = uncover(plan, CmpOp::Lt, &obs, None, &floats);
            select(plan, CmpOp::Lt, &floats).gap
        };
        let gap = narrowed(&[-0.5, 0.5]).expect("a gap");
        assert_eq!(
            gap.survivors(),
            [Mutation::ShiftF(0.25), Mutation::ShiftF(-0.25)]
        );
        assert_eq!(gap.representative(), Some(Mutation::ShiftF(0.25)));
        // Equal operands can still be asked for.
        assert!(matches!(
            gap,
            InputGap::EqualNeverObserved {
                never_equal: false,
                flip_left_out: true,
                ..
            }
        ));
        // Tests on one side only: a step away from them, and larger ones for a literal
        // that a step does not move (the report gives one).
        let steps = FAR_STEPS;
        let shifts = |all: Vec<f64>| all.into_iter().map(Mutation::ShiftF).collect::<Vec<_>>();
        assert_eq!(
            narrowed(&[-0.5]).expect("a gap").survivors(),
            shifts([&steps[..], &[-0.25]].concat())
        );
        assert_eq!(
            narrowed(&[0.5]).expect("a gap").survivors(),
            shifts([&[0.25][..], &steps.map(|step| -step)].concat())
        );
    }

    /// Equal operands seen and one outcome: the shifts that keep it are left, on the side
    /// where nothing was seen, and none that a test finds out. Checked with the values the
    /// tests gave.
    #[test]
    fn float_shifts_past_equal_operands_are_asked_for() {
        let floats = |m: Mutation| matches!(m, Mutation::ShiftF(_));
        let flips = |m: Mutation| matches!(m, Mutation::Op(_));
        for (op, others, sign) in [
            (CmpOp::Lt, [0.0, 0.5, 3.0], -1.0),
            (CmpOp::Ge, [0.0, 0.5, 3.0], -1.0),
            (CmpOp::Le, [0.0, -0.5, -3.0], 1.0),
            (CmpOp::Gt, [0.0, -0.5, -3.0], 1.0),
        ] {
            for seen in 1..=others.len() {
                let ds = &others[..seen];
                let mut obs = Obs::default();
                for d in ds {
                    obs.merge(&Obs::of_f(*d));
                }
                let narrowed = |selects: &dyn Fn(Mutation) -> bool| {
                    let plan = uncover(plan_cmp(op, &obs, None), op, &obs, None, selects);
                    select(plan, op, selects)
                };
                let plan = narrowed(&floats);
                let shifts = plan.gap.as_ref().expect("a gap").survivors();
                assert_eq!(
                    shifts,
                    FAR_STEPS.map(|step| Mutation::ShiftF(sign * step)),
                    "{op:?} {ds:?}"
                );
                assert!(plan.run.is_empty(), "{op:?} {ds:?}: {plan:?}");
                for shift in shifts {
                    let Mutation::ShiftF(s) = shift else {
                        panic!("{shift:?}")
                    };
                    for d in ds {
                        assert_eq!(eval_f(op, *d), eval_f(op, d - s), "{op:?} {d} {s}");
                    }
                    let told = s / 2.0;
                    assert_ne!(eval_f(op, told), eval_f(op, told - s), "{op:?} {told} {s}");
                }
                // The flip is run, and is no gap: equal operands tell.
                let plan = narrowed(&flips);
                assert!(
                    !matches!(plan.gap, Some(InputGap::EqualNeverObserved { .. })),
                    "{plan:?}"
                );
            }
            // Operands that are no floats, or without an order: nothing is known of a shift.
            for more in [Obs::of_rel(Rel::Equal), Obs::of_rel(Rel::Unordered)] {
                let mut obs = Obs::of_f(0.0);
                obs.merge(&more);
                assert_eq!(obs.float_gap_beside_equal(op), None);
            }
            assert_eq!(Obs::of_f(1.0).float_gap_beside_equal(op), None);
        }
        assert_eq!(Obs::of_f(0.0).float_gap_beside_equal(CmpOp::Eq), None);
    }

    /// Rows generated by `pict formal/pict/planner.pict /o:3 /e:formal/pict/planner.seed.tsv`.
    #[test]
    fn pict_table() {
        let table = include_str!("../tests/data/planner.pict.tsv");
        let mut rows = 0;
        for line in table.lines().skip(1) {
            let cols: Vec<&str> = line.split('\t').collect();
            let [op, below, equal, above, valued, literal, domain] = cols[..] else {
                panic!("bad row: {line}");
            };
            let op = match op {
                "lt" => CmpOp::Lt,
                "le" => CmpOp::Le,
                "gt" => CmpOp::Gt,
                "ge" => CmpOp::Ge,
                "eq" => CmpOp::Eq,
                "ne" => CmpOp::Ne,
                other => panic!("op {other}"),
            };
            let mut ds: Vec<i128> = vec![];
            match below {
                "none" => {}
                "adjacent" => ds.extend([-1, -4]),
                "far" => ds.extend([-3, -6]),
                other => panic!("below {other}"),
            }
            if equal == "yes" {
                ds.push(0);
            }
            match above {
                "none" => {}
                "adjacent" => ds.extend([1, 5]),
                "far" => ds.extend([3, 7]),
                other => panic!("above {other}"),
            }
            rows += 1;
            if valued == "no" {
                let mut obs = Obs::default();
                for d in &ds {
                    obs.merge(&Obs::of_rel(rel_of(*d)));
                }
                check_unvalued(op, &obs, &ds, line);
                continue;
            }
            // D = lhs - rhs. With the literal on the right, a tight lower bound on the other
            // operand is a lower bound on D; with the literal on the left it is an upper bound.
            let domain = match (literal, domain) {
                ("none", _) => None,
                (_, "wide") => Some((-40, 40)),
                ("rhs", "tight_low") | ("lhs", "tight_high") => Some((0, 40)),
                ("rhs", "tight_high") | ("lhs", "tight_low") => Some((-40, 0)),
                other => panic!("domain {other:?}"),
            };
            check_plan(op, &ds, domain);
        }
        assert_eq!(rows, table.lines().count() - 1);
        assert!(rows > 50, "the PICT table looks truncated: {rows} rows");
    }

    fn check_unvalued(op: CmpOp, obs: &Obs, ds: &[i128], ctx: &str) {
        let plan = plan_cmp(op, obs, None);
        for m in [
            Mutation::Const(true),
            Mutation::Const(false),
            Mutation::Negate,
        ]
        .into_iter()
        .chain(CmpOp::ALL.into_iter().map(Mutation::Op))
        {
            assert_eq!(
                infects(op, m, obs),
                brute_infects(op, m, ds),
                "infects {m:?} {ctx}"
            );
        }
        for m in &plan.run {
            assert!(
                brute_infects(op, *m, ds),
                "run {m:?} must be infected: {ctx}"
            );
        }
        if let Some(m) = plan.gap.as_ref().and_then(InputGap::representative) {
            assert!(
                !brute_infects(op, m, ds),
                "representative {m:?} is infected: {ctx}"
            );
        }
        match &plan.gap {
            Some(InputGap::Boundary { .. }) => panic!("unvalued site cannot shift: {ctx}"),
            Some(InputGap::EqualNeverObserved { flipped, .. }) => {
                assert!(!ds.contains(&0), "{ctx}");
                assert_eq!(op.flip_eq(), Some(*flipped), "{ctx}");
            }
            Some(InputGap::Unreached) => assert!(ds.is_empty(), "{ctx}"),
            _ => {}
        }
        // A shift on a reached site without values is never claimed to be safe.
        if op.is_ordering() && obs.reached() {
            assert!(infects(op, Mutation::Shift(1), obs), "{ctx}");
        }
    }

    #[test]
    fn logic_swap_never_changes_value_matches_pict_table() {
        let table = include_str!("../tests/data/logic-swap.pict.tsv");
        let mut rows = 0;
        for line in table.lines().skip(1).filter(|l| !l.trim().is_empty()) {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 5, "unexpected row: {line}");
            let and = match cols[0] {
                "and" => true,
                "or" => false,
                other => panic!("unexpected LogicOp: {other}"),
            };
            let obs = LogicObs {
                short: cols[1] == "true",
                rhs_true: cols[2] == "true",
                rhs_false: cols[3] == "true",
                rhs_started: cols[4] == "true",
            };
            let expected = if and {
                !obs.short && obs.rhs_true && !obs.rhs_false
            } else {
                !obs.short && !obs.rhs_true && obs.rhs_false
            };
            assert_eq!(
                obs.swap_never_changes_value(and),
                expected,
                "row={line} obs={obs:?}"
            );
            rows += 1;
        }
        assert!(rows >= 9, "expected PICT table rows, got {rows}");
    }

    #[test]
    fn truth_mask_matches_all_operators_and_relations() {
        let expected = [
            (CmpOp::Lt, [true, false, false, false]),
            (CmpOp::Le, [true, true, false, false]),
            (CmpOp::Gt, [false, false, true, false]),
            (CmpOp::Ge, [false, true, true, false]),
            (CmpOp::Eq, [false, true, false, false]),
            (CmpOp::Ne, [true, false, true, true]),
        ];
        let rels = [
            (1u8, Rel::Less),
            (2u8, Rel::Equal),
            (4u8, Rel::Greater),
            (8u8, Rel::Unordered),
        ];
        for (op, table) in expected {
            for (idx, (bit, rel)) in rels.into_iter().enumerate() {
                assert_eq!(op.truth_mask() & bit != 0, table[idx], "{op:?} {rel:?}");
                assert_eq!(op.eval_rel(rel), table[idx], "{op:?} {rel:?}");
            }
        }
    }

    #[test]
    fn unsigned_zero_classes() {
        use Mutation::{Negate, Op};
        for (op, left, right) in [
            (CmpOp::Gt, "((x != 0) as u8)", "0u8"),
            (CmpOp::Lt, "0u8", "((x != 0) as u8)"),
        ] {
            let mut run = vec![Negate, Op(CmpOp::Eq), Op(op.negated())];
            coalesce_unsigned(op, left, right, &mut run);
            assert_eq!(run, [Negate]);
            for x in 0..=u8::MAX {
                let d = if op == CmpOp::Gt {
                    i128::from(x)
                } else {
                    -i128::from(x)
                };
                assert_eq!(eval_mutated_d(op, run[0], d), x == 0);
            }
        }
        for left in [
            "generic",
            "x as u8",
            "x as T",
            "x.len()",
            "x as i8",
            "x as f32",
            "x as u16",
            "x + 1u8",
            "x as u8 + y",
        ] {
            let mut run = vec![Negate, Op(CmpOp::Eq)];
            coalesce_unsigned(CmpOp::Gt, left, "0u8", &mut run);
            assert_eq!(run, [Negate, Op(CmpOp::Eq)], "{left}");
        }
    }

    #[test]
    fn domain_equivalent_matches_exhaustive_evaluation() {
        let mutations = [
            Mutation::Const(false),
            Mutation::Const(true),
            Mutation::Negate,
            Mutation::Shift(-1),
            Mutation::Shift(1),
            Mutation::Op(CmpOp::Lt),
            Mutation::Op(CmpOp::Le),
            Mutation::Op(CmpOp::Gt),
            Mutation::Op(CmpOp::Ge),
            Mutation::Op(CmpOp::Eq),
            Mutation::Op(CmpOp::Ne),
        ];
        let domains = [
            (0i128, 255),
            (-255, 0),
            (-128, 127),
            (1, 10),
            (-10, -1),
            (0, 0),
            (-1, 1),
            (-5, -3),
            (3, 5),
        ];
        for op in CmpOp::ALL {
            for &(lo, hi) in &domains {
                for zero_unreachable in [false, true] {
                    for &m1 in &mutations {
                        for &m2 in &mutations {
                            let brute = (lo..=hi)
                                .filter(|&d| !(zero_unreachable && d == 0))
                                .all(|d| eval_mutated_d(op, m1, d) == eval_mutated_d(op, m2, d));
                            assert_eq!(
                                domain_equivalent(op, m1, m2, (lo, hi), zero_unreachable),
                                brute,
                                "{op:?} {m1:?} vs {m2:?} on [{lo}, {hi}] zero_unreachable={zero_unreachable}"
                            );
                        }
                    }
                }
            }
        }
        assert!(domain_equivalent(
            CmpOp::Gt,
            Mutation::Negate,
            Mutation::Op(CmpOp::Eq),
            (0, u64::MAX as i128),
            false,
        ));
        assert!(domain_equivalent(
            CmpOp::Lt,
            Mutation::Negate,
            Mutation::Op(CmpOp::Gt),
            (-100, 100),
            true,
        ));
        assert!(!domain_equivalent(
            CmpOp::Gt,
            Mutation::Shift(2),
            Mutation::Shift(2),
            (0, 10),
            false,
        ));
        // i128 overflow endpoints: Shift(-1) at i128::MAX and Shift(1) at i128::MIN are excluded.
        assert!(!domain_equivalent(
            CmpOp::Gt,
            Mutation::Shift(-1),
            Mutation::Const(true),
            (0, i128::MAX),
            false,
        ));
        assert!(!domain_equivalent(
            CmpOp::Lt,
            Mutation::Shift(1),
            Mutation::Const(true),
            (i128::MIN, 0),
            false,
        ));
    }
    const ORDERINGS: [CmpOp; 4] = [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];

    /// Checks what `within_reach` or `never_equal` made of a boundary gap against every
    /// difference there is: `ds` are the differences the tests gave, `can_be` all the
    /// differences the operands can have. Returns whether the gap was dropped.
    fn check_among(
        original: &InputGap,
        answer: &Option<InputGap>,
        op: CmpOp,
        ds: &[i128],
        can_be: &[i128],
        ctx: &str,
    ) -> bool {
        let InputGap::Boundary {
            min_shift,
            max_shift,
            ..
        } = original
        else {
            panic!("not a boundary gap: {ctx}");
        };
        let (min_shift, max_shift) = (*min_shift, *max_shift);
        // A threshold moved by `shift` answers `op` for the difference less the shift.
        let differs = |shift: i128, d: i128| op.eval_d(d) != op.eval_d(d - shift);
        let found_out = |shift: i128| ds.iter().any(|d| differs(shift, *d));
        let told_apart = |shift: i128| can_be.iter().any(|d| differs(shift, *d));
        // No test finds out a shift that was said to pass them all.
        for shift in min_shift..=max_shift {
            assert!(!found_out(shift), "shift {shift} is found out: {ctx}");
        }
        let Some(answer) = answer else {
            // A gap that was dropped hides nothing: no value there is tells any of its
            // shifts from the original.
            for shift in min_shift..=max_shift {
                assert!(
                    !told_apart(shift),
                    "dropped, but shift {shift} can be told apart: {ctx}"
                );
            }
            return true;
        };
        let InputGap::Boundary {
            min_shift: low,
            max_shift: high,
            missing,
            same,
        } = answer
        else {
            panic!("a boundary gap became {answer:?}: {ctx}");
        };
        assert_eq!((*low, *high), (min_shift, max_shift), "{ctx}");
        assert!(
            min_shift <= same.0 && same.0 <= 0 && 0 <= same.1 && same.1 <= max_shift,
            "same {same:?}: {ctx}"
        );
        // The shifts called the same are the same for every value there is, and the range
        // is exact: one more on either side is a mutant.
        for shift in same.0..=same.1 {
            assert!(
                !told_apart(shift),
                "shift {shift} is called the same: {ctx}"
            );
        }
        if same.1 < max_shift {
            assert!(told_apart(same.1 + 1), "same {same:?} ends early: {ctx}");
        }
        if same.0 > min_shift {
            assert!(told_apart(same.0 - 1), "same {same:?} starts late: {ctx}");
        }
        // Each value asked for can be made, was not given, and finds a survivor out.
        assert!(!missing.is_empty(), "{ctx}");
        for w in missing {
            assert!(can_be.contains(w), "{w} cannot be made: {ctx}");
            assert!(!ds.contains(w), "{w} was given: {ctx}");
            assert!(
                (min_shift..=max_shift).any(|shift| differs(shift, *w)),
                "{w} finds nothing out: {ctx}"
            );
        }
        // The survivors named are mutants that pass.
        let named = answer.survivors();
        assert!(!named.is_empty(), "{ctx}");
        for m in named.iter().chain(answer.representative().iter()) {
            let Mutation::Shift(shift) = *m else {
                panic!("{m:?} named for a boundary: {ctx}");
            };
            assert!(
                min_shift <= shift && shift <= max_shift,
                "{m:?} out of range: {ctx}"
            );
            assert!(!found_out(shift), "{m:?} is found out: {ctx}");
            assert!(told_apart(shift), "{m:?} is no mutant: {ctx}");
        }
        assert_eq!(answer.representative(), named.first().copied(), "{ctx}");
        false
    }

    /// Every reach that can be read for a type of `bits` bits.
    fn reaches_of(bits: u32) -> Vec<Reach> {
        let mut reaches: Vec<Reach> = (1..bits).map(|k| Reach::Multiples(1 << k)).collect();
        reaches.extend((0..1_i128 << bits).map(Reach::Bits));
        reaches.extend((1..=1_i128 << bits).map(Reach::Below));
        reaches
    }

    #[test]
    fn the_next_value_for_every_reach_of_a_small_type() {
        for reach in reaches_of(5) {
            let all: Vec<i128> = (-200..=200).filter(|v| reach.holds(*v)).collect();
            for value in -70..=70_i128 {
                assert_eq!(
                    reach.next_above(value),
                    all.iter().copied().find(|v| *v > value),
                    "{reach:?} above {value}"
                );
                assert_eq!(
                    reach.next_below(value),
                    all.iter().copied().rev().find(|v| *v < value),
                    "{reach:?} below {value}"
                );
            }
            for (low, high) in [(0, 31), (-16, 15), (3, 9), (-9, -3), (5, 5)] {
                let inside: Vec<i128> = (low..=high).filter(|v| reach.holds(*v)).collect();
                assert_eq!(
                    reach.within(low, high),
                    inside.first().copied().zip(inside.last().copied()),
                    "{reach:?} within {low}..={high}"
                );
            }
        }
    }

    /// Ground truth for `plan_cmp` followed by `within_reach`: every reach of a 4-bit
    /// type, unsigned and signed, every literal of the type on either side, every
    /// ordering operator, and every pair of values the expression can be as what the
    /// tests gave it (with and without the literal itself).
    #[test]
    fn gaps_within_reach_for_every_value_of_a_small_type() {
        let (mut kept, mut dropped) = (0u32, 0u32);
        for (low, high) in [(0_i128, 15), (-8, 7)] {
            for reach in reaches_of(4) {
                let values: Vec<i128> = (low..=high).filter(|v| reach.holds(*v)).collect();
                for literal in low..=high {
                    for literal_is_rhs in [true, false] {
                        let d_of = |v: i128| {
                            if literal_is_rhs {
                                v - literal
                            } else {
                                literal - v
                            }
                        };
                        let can_be: Vec<i128> = values.iter().map(|v| d_of(*v)).collect();
                        for (at, first) in values.iter().enumerate() {
                            for second in &values[at + 1..] {
                                for with_literal in [false, true] {
                                    if with_literal && !values.contains(&literal) {
                                        continue;
                                    }
                                    let mut ds = vec![d_of(*first), d_of(*second)];
                                    if with_literal {
                                        ds.push(0);
                                    }
                                    let obs = obs_of(&ds);
                                    for op in ORDERINGS {
                                        let Some(gap @ InputGap::Boundary { .. }) =
                                            plan_cmp(op, &obs, None).gap
                                        else {
                                            continue;
                                        };
                                        let answer = within_reach(
                                            gap.clone(),
                                            op,
                                            &obs,
                                            reach,
                                            literal,
                                            literal_is_rhs,
                                        );
                                        let ctx = format!(
                                            "{reach:?} in {low}..={high} {op:?} {literal} (rhs: {literal_is_rhs}) given {first}, {second}, literal: {with_literal}"
                                        );
                                        if check_among(&gap, &answer, op, &ds, &can_be, &ctx) {
                                            dropped += 1;
                                        } else {
                                            kept += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Both answers are met many times: the check is not empty on either side.
        assert!(
            kept > 100_000 && dropped > 1_000,
            "{kept} kept, {dropped} dropped"
        );
    }

    /// Ground truth for `never_equal` followed by `within_reach`, as a comparison inside
    /// `if a != b` whose operand has a reach is planned: the gap left asks only for
    /// differences that are not zero and that the expression can make. Every reach of a
    /// 4-bit type, every literal on either side, every ordering operator, every pair of
    /// values the tests gave (and the literal itself, where the guard then did not hold).
    #[test]
    fn gaps_of_operands_never_equal_within_reach_for_every_value_of_a_small_type() {
        let (mut kept, mut dropped) = (0u32, 0u32);
        for (low, high) in [(0_i128, 15), (-8, 7)] {
            for reach in reaches_of(4) {
                let values: Vec<i128> = (low..=high).filter(|v| reach.holds(*v)).collect();
                for literal in low..=high {
                    for literal_is_rhs in [true, false] {
                        let d_of = |v: i128| {
                            if literal_is_rhs {
                                v - literal
                            } else {
                                literal - v
                            }
                        };
                        for (at, first) in values.iter().enumerate() {
                            for second in &values[at + 1..] {
                                for with_literal in [false, true] {
                                    if with_literal && !values.contains(&literal) {
                                        continue;
                                    }
                                    let mut ds = vec![d_of(*first), d_of(*second)];
                                    if with_literal {
                                        ds.push(0);
                                    }
                                    let obs = obs_of(&ds);
                                    // Equal operands were given: the guard does not hold.
                                    let can_be: Vec<i128> = values
                                        .iter()
                                        .map(|v| d_of(*v))
                                        .filter(|d| obs.eq || *d != 0)
                                        .collect();
                                    for op in ORDERINGS {
                                        let Some(gap @ InputGap::Boundary { .. }) =
                                            plan_cmp(op, &obs, None).gap
                                        else {
                                            continue;
                                        };
                                        let answer =
                                            never_equal(gap.clone(), op, &obs).and_then(|gap| {
                                                within_reach(
                                                    gap,
                                                    op,
                                                    &obs,
                                                    reach,
                                                    literal,
                                                    literal_is_rhs,
                                                )
                                            });
                                        let ctx = format!(
                                            "never equal, {reach:?} in {low}..={high} {op:?} {literal} (rhs: {literal_is_rhs}) given {first}, {second}, literal: {with_literal}: {answer:?}"
                                        );
                                        if check_among(&gap, &answer, op, &ds, &can_be, &ctx) {
                                            dropped += 1;
                                        } else {
                                            kept += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            kept > 10_000 && dropped > 1_000,
            "{kept} kept, {dropped} dropped"
        );
    }

    #[test]
    fn operands_that_are_never_equal_have_no_gap_at_equal() {
        let can_be: Vec<i128> = (-16..=16).filter(|d| *d != 0).collect();
        for op in ORDERINGS {
            for below in -6..=-1_i128 {
                for above in 1..=6_i128 {
                    let ds = [below, above];
                    let obs = obs_of(&ds);
                    let ctx = format!("{op:?} given {below}, {above}");
                    // Without the guard there is always something to ask for: one of the
                    // two differences next to the boundary is zero.
                    let gap = plan_cmp(op, &obs, None).gap.expect(&ctx);
                    let answer = never_equal(gap.clone(), op, &obs);
                    let dropped = check_among(&gap, &answer, op, &ds, &can_be, &ctx);
                    // Nothing is left exactly when the tests gave both differences next
                    // to zero.
                    assert_eq!(dropped, below == -1 && above == 1, "{ctx}");
                    if let Some(InputGap::Boundary { missing, same, .. }) = &answer {
                        assert!(!missing.contains(&0), "equal operands are asked for: {ctx}");
                        // The operator with the other treatment of "equal" is one of the
                        // two shifts by one, and it is no mutant.
                        let flipped = op.flip_eq().unwrap();
                        let as_shift = [-1, 1]
                            .into_iter()
                            .find(|s| (-3..=3).all(|d| op.eval_d(d - s) == flipped.eval_d(d)))
                            .expect(&ctx);
                        assert!(same.0 <= as_shift && as_shift <= same.1, "{ctx}");
                    }
                }
            }
            // One outcome only: the other one is still to be asked for.
            for ds in [[1_i128, 2], [-2, -1]] {
                let obs = obs_of(&ds);
                let gap = plan_cmp(op, &obs, None).gap.unwrap();
                assert!(matches!(gap, InputGap::OneSided { .. }));
                assert_eq!(never_equal(gap.clone(), op, &obs), Some(gap));
            }
            // Operands without integer values (floats, `bool`, 128 bits): the operator
            // with the other treatment of "equal" answers alike for every relation that
            // is left, the one without an order included.
            let mut unvalued = Obs::of_rel(Rel::Less);
            unvalued.merge(&Obs::of_rel(Rel::Greater));
            let gap = plan_cmp(op, &unvalued, None).gap.unwrap();
            let InputGap::EqualNeverObserved { flipped, .. } = gap else {
                panic!("{gap:?}");
            };
            for rel in [Rel::Less, Rel::Greater, Rel::Unordered] {
                assert_eq!(op.eval_rel(rel), flipped.eval_rel(rel), "{op:?} {rel:?}");
            }
            assert_ne!(op.eval_rel(Rel::Equal), flipped.eval_rel(Rel::Equal));
            assert_eq!(never_equal(gap, op, &unvalued), None);
            // The tests gave equal operands after all: what was read from the source
            // does not hold, and nothing is dropped on its word.
            let obs = obs_of(&[-3, 0, 3]);
            let gap = plan_cmp(op, &obs, None).gap.unwrap();
            assert_eq!(never_equal(gap.clone(), op, &obs), Some(gap));
        }
        // `==` and `!=` have no boundary to move.
        for op in [CmpOp::Eq, CmpOp::Ne] {
            let obs = obs_of(&[-3, 3]);
            let gap = plan_cmp(op, &obs, None).gap.unwrap();
            assert_eq!(never_equal(gap.clone(), op, &obs), Some(gap));
        }
    }

    /// Floats that are never equal still have every difference between those the tests
    /// gave: "a difference other than zero is at least one" holds for integers only. A
    /// threshold moved by a float (`ShiftF`) inside the gap is a mutant there, and the
    /// gap that names it is kept.
    #[test]
    fn floats_that_are_never_equal_keep_the_differences_between_those_given() {
        // As the runtime applies `ShiftF(s)`: the operator on the difference less `s`.
        let eval_f = |op: CmpOp, d: f64| {
            op.eval_rel(match d.partial_cmp(&0.0) {
                Some(std::cmp::Ordering::Less) => Rel::Less,
                Some(std::cmp::Ordering::Equal) => Rel::Equal,
                Some(std::cmp::Ordering::Greater) => Rel::Greater,
                None => Rel::Unordered,
            })
        };
        for op in ORDERINGS {
            for (below, above) in [(-2.0, 2.0), (-2.5, 0.5), (-0.25, 8.0), (-1e-3, 1e-3)] {
                let mut obs = Obs::of_f(below);
                obs.merge(&Obs::of_f(above));
                let ctx = format!("{op:?} given {below}, {above}");
                let gap = plan_cmp(op, &obs, None).gap.expect(&ctx);
                assert!(
                    matches!(
                        gap,
                        InputGap::EqualNeverObserved {
                            float_gap: Some(_),
                            ..
                        }
                    ),
                    "{ctx}: {gap:?}"
                );
                let answer = never_equal(gap.clone(), op, &obs).expect(&ctx);
                // The same differences are left, marked: the operator with the other
                // treatment of "equal" is no mutant there and is not named.
                let InputGap::EqualNeverObserved {
                    flipped, float_gap, ..
                } = gap.clone()
                else {
                    unreachable!()
                };
                assert_eq!(
                    answer,
                    InputGap::EqualNeverObserved {
                        flipped,
                        float_gap,
                        never_equal: true,
                        flip_left_out: false
                    },
                    "{ctx}"
                );
                assert!(
                    !answer.survivors().contains(&Mutation::Op(flipped)),
                    "{ctx}: {:?}",
                    answer.survivors()
                );
                assert!(
                    matches!(answer.representative(), Some(Mutation::ShiftF(_))),
                    "{ctx}"
                );
                // Each float shift named passes the tests and is told apart by a
                // difference other than zero that no test gave.
                let shifts: Vec<f64> = gap
                    .survivors()
                    .into_iter()
                    .filter_map(|m| match m {
                        Mutation::ShiftF(s) => Some(s),
                        _ => None,
                    })
                    .collect();
                assert_eq!(shifts.len(), 2, "{ctx}");
                for s in shifts {
                    for d in [below, above] {
                        assert_eq!(eval_f(op, d), eval_f(op, d - s), "{ctx}: {s} found out");
                    }
                    let tells = s / 2.0;
                    assert!(tells != 0.0 && below < tells && tells < above, "{ctx}");
                    assert_ne!(eval_f(op, tells), eval_f(op, tells - s), "{ctx}: {s}");
                }
            }
        }
        // The case of the review: differences -2 and 2 leave a shift by 1, and a
        // difference of 0.5 finds it out.
        let mut obs = Obs::of_f(-2.0);
        obs.merge(&Obs::of_f(2.0));
        let gap = plan_cmp(CmpOp::Gt, &obs, None).gap.unwrap();
        let kept = never_equal(gap, CmpOp::Gt, &obs).expect("kept");
        assert!(
            kept.survivors().contains(&Mutation::ShiftF(1.0)),
            "{kept:?}"
        );
        assert_ne!(eval_f(CmpOp::Gt, 0.5), eval_f(CmpOp::Gt, 0.5 - 1.0));
    }

    /// Ground truth for the float shifts of a gap, on the smallest floats, where halving
    /// rounds: every float strictly between the two differences the tests gave is tried
    /// as a shift and as a difference. A shift that is named passes the tests, is not
    /// zero, and is told apart by the difference `float_shift_witness` gives, which is
    /// one that can occur (not zero where the operands are never equal). A gap that is
    /// dropped, or names no shift, hides no shift that some such difference tells apart.
    #[test]
    fn float_shifts_on_the_smallest_floats_are_mutants_or_not_named() {
        let tiny = |k: i64| {
            let magnitude = f64::from_bits(k.unsigned_abs());
            if k < 0 { -magnitude } else { magnitude }
        };
        let (mut named, mut dropped) = (0u32, 0u32);
        for op in ORDERINGS {
            for below in -5..=-1_i64 {
                for above in 1..=5_i64 {
                    let (lo, hi) = (tiny(below), tiny(above));
                    let mut obs = Obs::of_f(lo);
                    obs.merge(&Obs::of_f(hi));
                    let inside: Vec<f64> = (below + 1..above).map(tiny).collect();
                    let passes = |s: f64| {
                        eval_f(op, lo) == eval_f(op, lo - s) && eval_f(op, hi) == eval_f(op, hi - s)
                    };
                    let gap = plan_cmp(op, &obs, None).gap.unwrap();
                    for guarded in [false, true] {
                        let ctx = format!("{op:?} given {below}, {above} (guarded: {guarded})");
                        let can_be: Vec<f64> = inside
                            .iter()
                            .copied()
                            .filter(|d| !guarded || *d != 0.0)
                            .collect();
                        let tells =
                            |s: f64| can_be.iter().any(|d| eval_f(op, *d) != eval_f(op, *d - s));
                        let answer = if guarded {
                            never_equal(gap.clone(), op, &obs)
                        } else {
                            Some(gap.clone())
                        };
                        let shifts: Vec<f64> = answer
                            .iter()
                            .flat_map(|gap| gap.survivors())
                            .filter_map(|m| match m {
                                Mutation::ShiftF(s) => Some(s),
                                _ => None,
                            })
                            .collect();
                        for s in &shifts {
                            assert!(*s != 0.0 && passes(*s), "{ctx}: {s:e}");
                            let w = float_shift_witness(op, *s, (lo, hi), guarded)
                                .unwrap_or_else(|| panic!("{ctx}: no witness for {s:e}"));
                            assert!(can_be.contains(&w), "{ctx}: {w:e} cannot be");
                            assert_ne!(eval_f(op, w), eval_f(op, w - s), "{ctx}: {s:e} by {w:e}");
                        }
                        if shifts.is_empty() {
                            // Nothing named: no shift between the differences given is a
                            // mutant that passes the tests.
                            for s in &inside {
                                assert!(!(passes(*s) && tells(*s)), "{ctx}: {s:e} hidden");
                            }
                            dropped += 1;
                        } else {
                            named += 1;
                        }
                        if guarded && answer.is_some() {
                            assert!(!shifts.is_empty(), "{ctx}: a gap that names nothing");
                        }
                    }
                }
            }
        }
        assert!(
            named > 50 && dropped > 4,
            "{named} named, {dropped} dropped"
        );
        // The case of the review: the smallest differences there are leave no float
        // between them but zero, which cannot occur inside the guard.
        let mut obs = Obs::of_f(-f64::from_bits(1));
        obs.merge(&Obs::of_f(f64::from_bits(1)));
        for op in ORDERINGS {
            let gap = plan_cmp(op, &obs, None).gap.unwrap();
            assert_eq!(never_equal(gap.clone(), op, &obs), None, "{op:?}");
            assert!(
                !gap.survivors().contains(&Mutation::ShiftF(0.0)),
                "{op:?}: {:?}",
                gap.survivors()
            );
        }
    }

    /// Ground truth for `literal_shift_witness` next to literals of both float types:
    /// tests a few steps (of the literal's type) on either side of it, every operand
    /// value of that type in between tried. A value returned is one of them, not the
    /// literal inside a guard, and tells the moved literal apart, which passes the tests;
    /// where none is returned no such value tells a moved literal that passes them apart.
    #[test]
    fn operand_values_next_to_a_float_literal_are_values_of_its_type() {
        let mut found = 0u32;
        for single in [false, true] {
            // The neighbours of a value, `n` steps away, in the literal's type.
            let step = |v: f64, n: i64| {
                if single {
                    f64::from(f32::from_bits(((v as f32).to_bits() as i64 + n) as u32))
                } else {
                    f64::from_bits((v.to_bits() as i64 + n) as u64)
                }
            };
            for literal in [1.0, 0.1, 1e-3, 250.75] {
                let k = if single {
                    f64::from(literal as f32)
                } else {
                    literal
                };
                for below in 1..=4_i64 {
                    for above in 1..=4_i64 {
                        let values: Vec<f64> = (-below + 1..above).map(|n| step(k, n)).collect();
                        for literal_is_rhs in [true, false] {
                            let difference = |x: f64, at: f64| {
                                if literal_is_rhs { x - at } else { at - x }
                            };
                            let (a, b) = (
                                difference(step(k, -below), k),
                                difference(step(k, above), k),
                            );
                            let (lo, hi) = (a.min(b), a.max(b));
                            for op in ORDERINGS {
                                for never_equal in [false, true] {
                                    for s in [hi / 2.0, lo / 2.0] {
                                        let ctx = format!(
                                            "{op:?} {literal} (f32: {single}, rhs: {literal_is_rhs}) -{below} +{above} guarded {never_equal} shift {s:e}"
                                        );
                                        let toward = |d: f64| {
                                            let v = if literal_is_rhs { k + d } else { k - d };
                                            if single { f64::from(v as f32) } else { v }
                                        };
                                        let moved = toward(s);
                                        let differs = |x: f64| {
                                            eval_f(op, difference(x, k))
                                                != eval_f(op, difference(x, moved))
                                        };
                                        let passes = !differs(toward(lo)) && !differs(toward(hi));
                                        let answer = literal_shift_witness(
                                            op,
                                            s,
                                            (lo, hi),
                                            never_equal,
                                            literal,
                                            literal_is_rhs,
                                            single,
                                        );
                                        let can_be = |x: &f64| !(never_equal && *x == k);
                                        match answer {
                                            Some(x) => {
                                                assert!(
                                                    values.contains(&x) && can_be(&x),
                                                    "{ctx}: {x:e}"
                                                );
                                                assert!(
                                                    moved != k && passes && differs(x),
                                                    "{ctx}: {x:e}"
                                                );
                                                found += 1;
                                            }
                                            None => assert!(
                                                moved == k
                                                    || !passes
                                                    || !values
                                                        .iter()
                                                        .filter(|x| can_be(x))
                                                        .any(|x| differs(*x)),
                                                "{ctx}: a value tells it apart"
                                            ),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(found > 500, "{found}");
    }

    /// Tests on one side of a literal leave it room on the other: some step moves it to
    /// another number of its type wherever there is one, up to the largest.
    #[test]
    fn a_literal_of_any_size_has_a_step_to_the_side_without_tests() {
        for (step, largest, below) in [
            (
                FAR_STEPS[2],
                f64::from(f32::MAX),
                f64::from(f32::MAX.next_down()),
            ),
            (FAR_STEPS[4], f64::MAX, f64::MAX.next_down()),
        ] {
            assert_eq!(step, largest - below);
        }
        let mut checked = 0u32;
        for single in [false, true] {
            let (exponents, mantissa) = if single {
                (0..255u64, 23)
            } else {
                (0..2047, 52)
            };
            let value = |bits: u64| {
                if single {
                    f64::from(f32::from_bits(bits as u32))
                } else {
                    f64::from_bits(bits)
                }
            };
            let largest = if single {
                f64::from(f32::MAX)
            } else {
                f64::MAX
            };
            let ones = (1u64 << mantissa) - 1;
            for exponent in exponents {
                for low in [0, 1, ones / 4, ones - 1, ones] {
                    let magnitude = value(exponent << mantissa | low);
                    for literal in [magnitude, -magnitude] {
                        for literal_is_rhs in [true, false] {
                            for op in ORDERINGS {
                                let mut obs = Obs::default();
                                obs.merge(&Obs::of_f(0.0));
                                let range = obs.float_gap_beside_equal(op).unwrap();
                                let gap = InputGap::EqualNeverObserved {
                                    flipped: op.flip_eq().unwrap(),
                                    float_gap: Some(range),
                                    never_equal: true,
                                    flip_left_out: false,
                                };
                                let found = gap.survivors().into_iter().any(|m| {
                                    let Mutation::ShiftF(s) = m else {
                                        panic!("{m:?}")
                                    };
                                    let side = (literal, literal_is_rhs, single);
                                    literal_shift_witness(
                                        op, s, range, true, side.0, side.1, side.2,
                                    )
                                    .is_some()
                                });
                                let up = (range.1 > 0.0) == literal_is_rhs;
                                let end = if up { largest } else { -largest };
                                assert_eq!(
                                    found,
                                    literal != end,
                                    "{op:?} {literal:e} (f32: {single}, rhs: {literal_is_rhs})"
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 100_000, "{checked}");
    }

    /// What `instrument::reach` reads from the last operation of an expression, at the
    /// full width of each integer type and with arithmetic that wraps
    /// (`formal/lean/Planner.lean` proves the same over the mathematical integers:
    /// `wrapped_multiple`, `masked_within`, `remainder_below`).
    mod wrapping {
        use super::super::Reach;
        use crate::instrument::reach;
        use proptest::prelude::*;

        macro_rules! reach_holds_when_wrapping {
            ($($ty:ty)*) => {
                proptest! {
                    #[test]
                    fn what_is_read_from_the_last_operation_holds_at_full_width(
                        seed in any::<i64>(),
                        other in any::<i64>(),
                        power in 1u32..63,
                        bits in 1u32..=100,
                    ) {$(
                        let x = seed as $ty;
                        let width = <$ty>::BITS;
                        let bounds = (<$ty>::MIN as i128, <$ty>::MAX as i128);
                        let ctx = format!("{} x = {x}", stringify!($ty));

                        // `x * 2^k`, for a power of two the type has.
                        let most = if <$ty>::MIN == 0 { width - 1 } else { width - 2 };
                        let power = 1 + power % most;
                        let factor: $ty = 1 << power;
                        let read = reach(&format!("x * {factor}"));
                        prop_assert_eq!(read, Some((Reach::Multiples(factor as i128), None)));
                        prop_assert!(
                            Reach::Multiples(factor as i128).holds(x.wrapping_mul(factor) as i128),
                            "{} * {}", ctx, factor
                        );

                        // `x << n`: by the remainder of `n` where it is the width or more.
                        let read = reach(&format!("x << {bits}"));
                        prop_assert_eq!(read, Some((Reach::Multiples(1 << bits), Some(bits))));
                        let shifted = x.wrapping_shl(bits) as i128;
                        match Reach::of_shift(bits, bounds) {
                            Some(shift) => {
                                prop_assert!(shift.holds(shifted), "{} << {}", ctx, bits);
                                if bits < width {
                                    prop_assert_eq!(shift, Reach::Multiples(1 << bits));
                                }
                            }
                            // Nothing is read where nothing is shifted in fact.
                            None => prop_assert_eq!(bits % width, 0),
                        }

                        // `x & mask`, for a mask that is not negative.
                        let mask = other as $ty;
                        if mask as i128 >= 0 {
                            let read = reach(&format!("x & {mask}"));
                            prop_assert_eq!(read, Some((Reach::Bits(mask as i128), None)));
                            prop_assert!(
                                Reach::Bits(mask as i128).holds((x & mask) as i128),
                                "{} & {}", ctx, mask
                            );
                        }

                        // `x % limit`, for a limit above zero.
                        let limit = other as $ty;
                        if limit as i128 >= 1 {
                            let read = reach(&format!("x % {limit}"));
                            prop_assert_eq!(read, Some((Reach::Below(limit as i128), None)));
                            prop_assert!(
                                Reach::Below(limit as i128).holds(x.wrapping_rem(limit) as i128),
                                "{} % {}", ctx, limit
                            );
                        }
                    )*}
                }
            };
        }
        reach_holds_when_wrapping!(u8 u16 u32 u64 usize i8 i16 i32 i64 isize);

        /// A factor that is not a power of two says nothing once the product wraps
        /// (`other_factor_wraps_off` in the Lean file), and nothing is read from it.
        #[test]
        fn a_product_by_another_factor_is_not_read() {
            assert_eq!(86u8.wrapping_mul(3) % 3, 2);
            assert_eq!(reach("x * 3"), None);
            assert_eq!(reach("x * 1"), None);
            assert_eq!(reach("x & -16"), None);
            assert_eq!(reach("x % 0"), None);
        }
    }
}
