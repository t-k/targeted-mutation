//! Finds `a * b / c` on integer parameters: dividing first rounds earlier, which only
//! inputs that are not multiples of `c` can tell.

use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{BinOp, Expr, FnArg, Item, Pat, Type};

use super::{Candidate, Edit, Scenario};

/// The largest value of an integer type that a literal of it can be on every target.
fn largest(ty: &Type) -> Option<u128> {
    let Type::Path(path) = ty else { return None };
    largest_named(path.path.get_ident()?)
}

fn largest_named(ty: &syn::Ident) -> Option<u128> {
    let bits = match ty.to_string().as_str() {
        "u8" => 8,
        "u16" | "usize" => 16,
        "u32" => 32,
        "u64" => 64,
        "u128" => 128,
        "i8" => 7,
        "i16" | "isize" => 15,
        "i32" => 31,
        "i64" => 63,
        "i128" => 127,
        _ => return None,
    };
    Some(if bits == 128 {
        u128::MAX
    } else {
        (1 << bits) - 1
    })
}

/// A factor of the product: the parameter it is, and the largest value of the type it has
/// there (the parameter's own, or the one it is cast or converted to), where that type is
/// a known integer type.
#[derive(Clone, Copy)]
struct Factor {
    parameter: usize,
    largest: Option<u128>,
}

/// The parameter an operand is: its name alone, in parentheses, cast (`x as u64`) or
/// converted (`u64::from(x)`).
fn factor(expr: &Expr, params: &[(&syn::Ident, u128)]) -> Option<Factor> {
    match expr {
        Expr::Path(_) => {
            let name = super::path_ident(expr)?;
            let parameter = params.iter().position(|(known, _)| *known == name)?;
            Some(Factor {
                parameter,
                largest: Some(params[parameter].1),
            })
        }
        Expr::Paren(inner) => factor(&inner.expr, params),
        Expr::Group(inner) => factor(&inner.expr, params),
        Expr::Cast(cast) => Some(Factor {
            largest: largest(&cast.ty),
            ..factor(&cast.expr, params)?
        }),
        Expr::Call(call) if call.args.len() == 1 => {
            let Expr::Path(function) = call.func.as_ref() else {
                return None;
            };
            let segments = &function.path.segments;
            if segments.len() != 2 || segments[1].ident != "from" {
                return None;
            }
            Some(Factor {
                largest: largest_named(&segments[0].ident),
                ..factor(&call.args[0], params)?
            })
        }
        _ => None,
    }
}

/// `a * b / c` in the body of a function: the division, the two factors as parameters,
/// and the divisor.
struct Scaled<'a> {
    division: &'a syn::ExprBinary,
    product: &'a syn::ExprBinary,
    first: usize,
    second: usize,
    divisor: u128,
    /// The largest value the product can have without overflowing: that of the type its
    /// factors have. `None` where that type is not a known integer type.
    largest_product: Option<u128>,
}

struct Finder<'a, 'n> {
    params: &'n [(&'a syn::Ident, u128)],
    found: Vec<Scaled<'a>>,
}

impl<'a> Visit<'a> for Finder<'a, '_> {
    fn visit_expr_binary(&mut self, node: &'a syn::ExprBinary) {
        let mut left = node.left.as_ref();
        while let Expr::Paren(inner) = left {
            left = &inner.expr;
        }
        if let (BinOp::Div(_), Expr::Binary(product)) = (&node.op, left)
            && matches!(product.op, BinOp::Mul(_))
            && let Some(divisor) =
                super::common::unsigned_literal(&node.right).filter(|divisor| *divisor >= 2)
            && let Some(first) = factor(&product.left, self.params)
            && let Some(second) = factor(&product.right, self.params)
            && first.parameter != second.parameter
        {
            self.found.push(Scaled {
                division: node,
                product,
                first: first.parameter,
                second: second.parameter,
                divisor,
                // Both factors have the product's type: the smaller bound holds even if
                // one of them was read as a wider type than it is.
                largest_product: first.largest.zip(second.largest).map(|(a, b)| a.min(b)),
            });
        }
        syn::visit::visit_expr_binary(self, node);
    }
    // A closure or an inner function has names of its own.
    fn visit_expr_closure(&mut self, _: &'a syn::ExprClosure) {}
    fn visit_item(&mut self, _: &'a Item) {}
}

/// The remainder that makes dividing first give less, and the value of the first factor
/// that has it: `(a0 / c) * c + ceil(c / b0)`. With `r = a mod c`, multiplying first
/// gives `floor(r * b / c)` more than dividing first, and this is the least `r` for which
/// that is 1 or more. `None` when `b0` is too small for any remainder to show.
fn telling_input(a0: u128, b0: u128, divisor: u128) -> Option<u128> {
    if b0 < 2 {
        return None;
    }
    let remainder = divisor.div_ceil(b0);
    (remainder < divisor)
        .then(|| (a0 / divisor).checked_mul(divisor)?.checked_add(remainder))
        .flatten()
}

/// An operand as it can stand next to another operator.
fn operand(source: &str, expr: &Expr) -> Option<String> {
    let text = source.get(expr.span().byte_range())?;
    Some(match expr {
        Expr::Path(_) | Expr::Paren(_) | Expr::Call(_) | Expr::Lit(_) => text.to_string(),
        _ => format!("({text})"),
    })
}

pub(super) fn discover(source: &str, file: &syn::File, out: &mut Vec<Candidate>) {
    let mut calls = None;
    for item in &file.items {
        let Item::Fn(function) = item else { continue };
        let signature = &function.sig;
        if !super::common::is_plain_fn(function, super::common::Allow::NOTHING) {
            continue;
        }
        // Every parameter is an integer under a plain name: then a call with literals
        // can be written.
        let Some(params) = signature
            .inputs
            .iter()
            .map(|input| {
                let FnArg::Typed(typed) = input else {
                    return None;
                };
                let Pat::Ident(name) = typed.pat.as_ref() else {
                    return None;
                };
                Some((&name.ident, largest(&typed.ty)?))
            })
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let mut finder = Finder {
            params: &params,
            found: vec![],
        };
        finder.visit_block(&function.block);
        for scaled in finder.found {
            let span = scaled.division.span().byte_range();
            let (Some(first), Some(second), Some(divisor)) = (
                operand(source, &scaled.product.left),
                operand(source, &scaled.product.right),
                source.get(scaled.division.right.span().byte_range()),
            ) else {
                continue;
            };
            if source.get(span.clone()).is_none() {
                continue;
            }
            let name = signature.ident.to_string();
            // The calls of the tests that give every parameter an integer literal.
            let seeds: Vec<Vec<u128>> = calls
                .get_or_insert_with(|| super::common::test_calls(file))
                .get(&name)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter(|args| args.len() == params.len())
                .filter_map(|args| args.iter().map(super::common::unsigned_literal).collect())
                .collect();
            let factor = params[scaled.first].0;
            // A call of the tests with one argument changed: first one whose value is a
            // multiple, where the change is the smallest that shows.
            let mut ordered: Vec<&Vec<u128>> = seeds.iter().collect();
            ordered.sort_by_key(|args| args[scaled.first] % scaled.divisor != 0);
            let scenario = ordered.into_iter().find_map(|args| {
                let value =
                    telling_input(args[scaled.first], args[scaled.second], scaled.divisor)?;
                if value > params[scaled.first].1 {
                    return None;
                }
                // The input has to run on the code as it is: a product past its type
                // panics there (or wraps), and shows nothing of the rounding.
                if value.checked_mul(args[scaled.second])? > scaled.largest_product? {
                    return None;
                }
                let mut args = args.clone();
                args[scaled.first] = value;
                let args: Vec<String> = args.iter().map(u128::to_string).collect();
                Some(Scenario {
                    expression: format!("{name}({})", args.join(", ")),
                    guidance: Some(format!("The tests pass with the division by {} done first; this {} is not a multiple of it.", scaled.divisor, crate::report::code_span(&factor.to_string()))),
                    ..Scenario::default()
                })
            });
            out.push(Candidate {
                edits: vec![Edit {
                    span,
                    replacement: format!("(({first} / {divisor}) * {second})"),
                }],
                scope: scaled.division.span().start().line..=scaled.division.span().end().line,
                signature_lines: vec![signature.span().start().line],
                description: format!(
                    "{} (divide before multiplying)",
                    crate::report::code_span(&format!("{first} / {divisor} * {second}"))
                ),
                rule: "division-order",
                existing: false,
                advice: None,
                file: Default::default(),
                finding_at: None,
                scenarios: scenario.into_iter().collect(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates(source: &str) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        discover(source, &syn::parse_file(source).unwrap(), &mut candidates);
        candidates
    }

    const TESTS: &str = "
        #[cfg(test)]
        mod tests {
            use super::*;
            #[test]
            fn round_amounts() {
                assert_eq!(fee(10_000, 125), 125);
                assert_eq!(fee(20_000u64, 250), 500);
            }
        }";

    #[test]
    fn dividing_first_is_tried_with_an_input_that_tells() {
        let source =
            format!("pub fn fee(cents: u64, bps: u64) -> u64 {{ cents * bps / 10_000 }}{TESTS}");
        let all = candidates(&source);
        assert_eq!(all.len(), 1);
        let candidate = &all[0];
        assert_eq!(
            &source[candidate.edits[0].span.clone()],
            "cents * bps / 10_000"
        );
        assert_eq!(candidate.edits[0].replacement, "((cents / 10_000) * bps)");
        assert_eq!(
            candidate.description,
            "`cents / 10_000 * bps` (divide before multiplying)"
        );
        assert_eq!(candidate.scope, 1..=1);
        assert_eq!(candidate.signature_lines, [1]);
        let scenario = &candidate.scenarios[0];
        // 80 is the least remainder with 80 * 125 >= 10000.
        assert_eq!(scenario.expression, "fee(10080, 125)");
        assert_eq!(
            scenario.guidance.as_deref(),
            Some(
                "The tests pass with the division by 10000 done first; this `cents` is not a multiple of it."
            )
        );
    }

    #[test]
    fn the_shapes_that_are_a_product_divided_by_a_literal() {
        for (body, replacement) in [
            ("(cents * bps) / 100", "((cents / 100) * bps)"),
            (
                "(cents as u64) * (bps as u64) / 100",
                "(((cents as u64) / 100) * (bps as u64))",
            ),
            (
                "cents as u64 * bps as u64 / 100",
                "(((cents as u64) / 100) * (bps as u64))",
            ),
            (
                "u64::from(cents) * u64::from(bps) / 100u64",
                "((u64::from(cents) / 100u64) * u64::from(bps))",
            ),
            ("bps * cents / (100)", "((bps / (100)) * cents)"),
            ("1 + cents * bps / 100 - 2", "((cents / 100) * bps)"),
        ] {
            let source = format!("fn fee(cents: u32, bps: u32) -> u64 {{ ({body}) as u64 }}");
            let all = candidates(&source);
            assert_eq!(all.len(), 1, "{body}");
            assert_eq!(all[0].edits[0].replacement, replacement, "{body}");
            // No call in the tests: tried all the same, with nothing to suggest.
            assert!(all[0].scenarios.is_empty(), "{body}");
        }
        for body in [
            "cents * bps",
            "cents / 100 * bps",
            "cents * bps / 1",
            "cents * bps / bps",
            "cents * 3 / 100",
            "cents * cents / 100",
            "cents + bps / 100",
            "cents * bps % 100",
            "(|bps: u32| cents * bps / 100)(bps)",
            "{ fn inner(cents: u32, bps: u32) -> u32 { cents * bps / 100 } inner(cents, bps) }",
            "cents * other() / 100",
        ] {
            let source = format!("fn fee(cents: u32, bps: u32) -> u32 {{ {body} }}");
            assert!(candidates(&source).is_empty(), "{body}");
        }
        for signature in [
            "fn fee<T>(cents: u32, bps: u32) -> u32",
            "async fn fee(cents: u32, bps: u32) -> u32",
            "unsafe fn fee(cents: u32, bps: u32) -> u32",
            "const fn fee(cents: u32, bps: u32) -> u32",
            "extern \"C\" fn fee(cents: u32, bps: u32) -> u32",
            "#[cfg(unix)] fn fee(cents: u32, bps: u32) -> u32",
            "fn fee(cents: f64, bps: u32) -> u32",
            "fn fee((cents, bps): (u32, u32)) -> u32",
            "fn fee(cents: u32, bps: u32, name: &str) -> u32",
        ] {
            let source = format!("{signature} {{ cents * bps / 100 }}");
            assert!(candidates(&source).is_empty(), "{signature}");
        }
        // A method takes `self`: not a call that can be written with literals.
        let method =
            "struct S; impl S { fn fee(&self, cents: u32, bps: u32) -> u32 { cents * bps / 100 } }";
        assert!(candidates(method).is_empty());
    }

    /// The suggestion for `fn fee(cents: T, bps: T, flat: T) -> T { cents * bps / 50 + flat }`
    /// with these tests.
    fn suggested(ty: &str, tests: &str) -> Option<(String, String)> {
        let source = format!(
            "fn fee(cents: {ty}, bps: {ty}, flat: {ty}) -> {ty} {{ cents * bps / 50 + flat }}\n\
             #[test] fn t() {{ {tests} }}"
        );
        let mut all = candidates(&source);
        assert_eq!(all.len(), 1, "{tests}");
        all.remove(0)
            .scenarios
            .pop()
            .map(|scenario| (scenario.expression, scenario.guidance.unwrap()))
    }

    const GUIDANCE: &str =
        "The tests pass with the division by 50 done first; this `cents` is not a multiple of it.";

    /// `fee(a, b, c)` as suggested, checked to run on the original: `a * b` fits `u16`.
    fn fee_u16(a: u16, b: u16, c: u16) -> Option<(String, String)> {
        assert!(
            a.checked_mul(b).is_some(),
            "{a} * {b} overflows the original"
        );
        Some((format!("fee({a}, {b}, {c})"), GUIDANCE.to_string()))
    }

    #[test]
    fn the_call_to_change_is_one_of_the_tests() {
        let with = |tests: &str| suggested("u16", tests);
        // The other arguments stay as the test has them.
        assert_eq!(with("assert_eq!(fee(100, 5, 7), 17);"), fee_u16(110, 5, 7));
        // A factor of 1 or 0 shows nothing, a call that is no literal cannot be changed,
        // and neither can one of another shape.
        assert_eq!(with("assert_eq!(fee(100, 1, 0), 2); fee(50, 0, 0);"), None);
        assert_eq!(with("let c = 100; assert_eq!(fee(c, 5, 7), 17);"), None);
        assert_eq!(with("assert_eq!(other(100, 5, 7), 17); fee(1, 2);"), None);
        assert_eq!(with(""), None);
        // A call whose value is a multiple is preferred; with none, any call serves.
        assert_eq!(with("fee(51, 2, 0); fee(100, 10, 0);"), fee_u16(105, 10, 0));
        assert_eq!(with("fee(51, 2, 0);"), fee_u16(75, 2, 0));
        // Calls outside the tests are not the tests' inputs.
        let source = "fn fee(cents: u8, bps: u8) -> u8 { cents * bps / 50 }\n\
                      fn user() -> u8 { fee(100, 5) }";
        assert!(candidates(source)[0].scenarios.is_empty());
    }

    /// The suggested input runs on the original: neither it nor the product overflows.
    #[test]
    fn the_suggested_input_does_not_overflow_the_original() {
        // A value the type cannot hold is not suggested: 250 + 25 is past `u8`.
        assert_eq!(suggested("u8", "fee(250, 2, 0);"), None);
        // 2602 * 25 = 65 050 fits `u16`; 2652 * 25 = 66 300 does not, and the next call serves.
        assert_eq!(suggested("u16", "fee(2600, 25, 0);"), fee_u16(2602, 25, 0));
        assert_eq!(suggested("u16", "fee(2650, 25, 0);"), None);
        assert_eq!(
            suggested("u16", "fee(2650, 25, 0); fee(100, 5, 0);"),
            fee_u16(110, 5, 0)
        );
        // The product is of the type the factors are converted to.
        let widened = |body: &str, tests: &str| {
            let source = format!(
                "fn fee(cents: u16, bps: u16) -> u64 {{ {body} }}\n#[test] fn t() {{ {tests} }}"
            );
            candidates(&source)
                .pop()
                .unwrap()
                .scenarios
                .pop()
                .map(|scenario| scenario.expression)
        };
        for body in [
            "cents as u64 * bps as u64 / 50",
            "u64::from(cents) * u64::from(bps) / 50",
            "(cents as u64) * u64::from(bps) / 50",
        ] {
            assert_eq!(
                widened(body, "fee(2650, 25);").as_deref(),
                Some("fee(2652, 25)"),
                "{body}"
            );
        }
        assert_eq!(
            widened("(cents as u32 * bps as u32 / 50) as u64", "fee(2650, 25);").as_deref(),
            Some("fee(2652, 25)")
        );
        assert_eq!(
            widened("(cents as u16 * bps as u16 / 50) as u64", "fee(2650, 25);"),
            None
        );
        // A type the product cannot be told of: nothing is suggested.
        assert_eq!(
            widened("cents as Amount * bps as Amount / 50", "fee(2650, 25);"),
            None
        );
    }

    /// The tests' inputs are the calls in the tests: by the function's name or through
    /// `super::` / `crate::`, in any assertion macro, and not in other code.
    #[test]
    fn the_seeds_are_calls_in_the_tests() {
        let seeded = |code: &str| {
            let source =
                format!("fn fee(cents: u16, bps: u16) -> u16 {{ cents * bps / 50 }}\n{code}");
            candidates(&source)
                .pop()
                .unwrap()
                .scenarios
                .pop()
                .map(|scenario| scenario.expression)
        };
        for in_test in [
            "#[test] fn t() { fee(100, 5); }",
            "#[test] fn t() { assert!(fee(100, 5) > 0); }",
            "#[test] fn t() { debug_assert!(fee(100, 5) > 0); }",
            "#[test] fn t() { debug_assert_ne!(fee(100, 5), 0); }",
            "#[test] fn t() { assert_eq!(fee((100), 5), 10); }",
            "mod tests { #[test] fn t() { super::fee(100, 5); } }",
            "#[test] fn t() { crate::fee(100, 5); }",
        ] {
            assert_eq!(seeded(in_test).as_deref(), Some("fee(110, 5)"), "{in_test}");
        }
        for outside in [
            "struct S; impl S { fn m(&self) -> u16 { fee(100, 5) } }",
            "const C: u16 = fee(100, 5);",
            "static S: u16 = fee(100, 5);",
            "fn user() -> u16 { fee(100, 5) }",
            "#[cfg(test)] mod tests { fn helper() -> u16 { fee(100, 5) } }",
            "#[test] fn t() { other::fee(100, 5); }",
            "#[test] fn t() { Prices::fee(100, 5); }",
        ] {
            assert_eq!(seeded(outside), None, "{outside}");
        }
    }

    #[test]
    fn the_input_is_the_least_that_tells_the_two_apart() {
        // Over every small case: multiplying first gives floor((a mod c) * b / c) more,
        // and the suggested value is the least above the multiple where that is not 0.
        for divisor in 2..=24u128 {
            for a in 0..=60u128 {
                for b in 0..=30u128 {
                    let (first, second) = (a * b / divisor, (a / divisor) * b);
                    assert_eq!(first - second, (a % divisor) * b / divisor);
                    let base = (a / divisor) * divisor;
                    match telling_input(a, b, divisor) {
                        Some(value) => {
                            assert!(base < value && value < base + divisor);
                            assert_ne!(value * b / divisor, (value / divisor) * b);
                            for less in base..value {
                                assert_eq!(less * b / divisor, (less / divisor) * b);
                            }
                        }
                        None => {
                            for other in base..base + divisor {
                                assert_eq!(other * b / divisor, (other / divisor) * b);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(telling_input(10_000, 125, 10_000), Some(10_080));
        // A value past the largest there is, is none.
        assert_eq!(telling_input(u128::MAX, 2, 4), Some(u128::MAX - 1));
        assert_eq!(telling_input(u128::MAX, 2, u128::MAX), None);
    }

    #[test]
    fn the_largest_literal_of_each_type() {
        let of = |name: &str| largest(&syn::parse_str::<Type>(name).unwrap());
        assert_eq!(of("u8"), Some(255));
        assert_eq!(of("i8"), Some(127));
        assert_eq!(of("usize"), Some(65_535));
        assert_eq!(of("isize"), Some(32_767));
        assert_eq!(of("u64"), Some(u128::from(u64::MAX)));
        assert_eq!(of("i64"), Some(i64::MAX as u128));
        assert_eq!(of("u128"), Some(u128::MAX));
        assert_eq!(of("i128"), Some(i128::MAX as u128));
        assert_eq!(of("f64"), None);
        assert_eq!(of("&u8"), None);
    }
}
